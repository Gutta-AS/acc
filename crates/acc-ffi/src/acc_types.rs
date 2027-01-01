//! FFI mirrors of acc-core types, with conversions.
//!
//! Items cross typed ([`AccItemDetail`]), the same shape whatever the
//! harness. Free-form JSON (tool arguments, the harness's own frames) crosses
//! as JSON strings.

use std::collections::HashMap;

use acc_core::command::{
    Apply, Attachment, Choice, Command, CommandEntry, CommandInput, CommandSource, Exec as CmdExec,
    OptionDef, OptionId,
};
use acc_core::detached::{FeedEntry, FeedPath, Listing, Status};
use acc_core::event::{
    Approval, ApprovedBy, AuthMethod, Event, Goal, GoalStatus, ItemKind, Panel, PanelAction, PanelRow,
    PanelSection, PermissionOption, PermissionOptionKind, Plan, PlanEntry, PlanPriority, PlanStatus, Quota,
    QuotaWindow, TerminalAuth, Usage,
};
use acc_core::harness::{Availability, Compat, Launcher};
use acc_core::item::{DiffLine, FileChangeKind, FileDiff, Hunk, ItemDetail, LineTag, ToolKind};
use acc_core::policy::{Decision, Rule};
use acc_core::progress::{Activity, CurrentItem, PlanCounts, Progress};
use acc_core::sandbox::{Applied, Preset, Rules, Sandbox, Support};
use acc_core::session::{LaunchRequest, Outbound, Permission, SessionSpec, Update};
use acc_core::state::{BlockKind, RunState, SessionState, StateSource};
use acc_core::transcript::{Item, ItemChange, ItemStatus};
use acc_core::usage::{AccountUsage, Bucket, DayUsage, HarnessSpend, Spend, UsageRecord, UsageRollup};
use acc_core::watch::{Hook, HostEvent, HostState};
use acc_core::{Exec, Harness};
use serde_json::Value;

fn json(v: &Value) -> String {
    if v.is_null() { String::new() } else { v.to_string() }
}

macro_rules! mirror_enum {
    ($(#[$m:meta])* $ffi:ident <=> $core:ty { $($v:ident),* $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
        pub enum $ffi { $($v),* }
        impl From<$core> for $ffi {
            fn from(v: $core) -> Self { match v { $(<$core>::$v => $ffi::$v),* } }
        }
        impl From<$ffi> for $core {
            fn from(v: $ffi) -> Self { match v { $($ffi::$v => <$core>::$v),* } }
        }
    };
}

mirror_enum!(
    /// A supported agent harness.
    AccHarness <=> Harness { Claude, Codex, Cursor, Copilot, Pi, Opencode, Antigravity, Vibe }
);
mirror_enum!(AccBlockKind <=> BlockKind { Permission, Question, Auth });
mirror_enum!(AccStateSource <=> StateSource { Heuristic, ScreenMatch, Transcript, Osc7501, Native });
mirror_enum!(AccItemKind <=> ItemKind { UserMessage, AgentMessage, Reasoning, ToolCall, CommandExecution, FileChange, Subagent });
mirror_enum!(AccItemStatus <=> ItemStatus { Running, Completed, Failed });
mirror_enum!(
    /// ACC's kind of tool, the same on every harness.
    AccToolKind <=> ToolKind { Shell, Edit, Read, Fetch, Mcp, Other }
);
mirror_enum!(AccOptionId <=> OptionId { Model, Effort, Mode, Permission });
mirror_enum!(AccPlanStatus <=> PlanStatus { Pending, InProgress, Completed });
mirror_enum!(AccPlanPriority <=> PlanPriority { High, Medium, Low });
mirror_enum!(AccGoalStatus <=> GoalStatus { Active, Paused, Blocked, UsageLimited, BudgetLimited, Complete });
mirror_enum!(AccApply <=> Apply { Live, NextTurn, Restart });
mirror_enum!(AccCommandSource <=> CommandSource { Builtin, Custom, Skill, Mcp, Plugin, Acc });
mirror_enum!(AccFileChangeKind <=> FileChangeKind { Add, Delete, Update, Rename });
mirror_enum!(AccLineTag <=> LineTag { Context, Add, Remove });
mirror_enum!(
    /// A harness version against the range ACC was tested with.
    AccCompat <=> Compat { Tested, Newer, Older, Unknown }
);
mirror_enum!(
    /// What answering with a permission option does.
    AccPermissionOptionKind <=> PermissionOptionKind { AllowOnce, AllowAlways, RejectOnce, RejectAlways }
);
mirror_enum!(
    /// Who approves a tool call: the harness on its own (`Agent`), a
    /// person it escalated to (`User`), or ACC's policy.
    AccApprovedBy <=> ApprovedBy { Agent, User, Policy }
);
mirror_enum!(
    /// What a session follower recorded.
    AccHostState <=> HostState { Blocked, Done, Error, Exited }
);
mirror_enum!(
    /// Whether a policy rule allows or denies.
    AccDecision <=> Decision { Allow, Deny }
);

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccRunState {
    Idle,
    Working { progress: Option<u8> },
    Blocked { kind: AccBlockKind },
    Done,
    Waiting,
    Error,
    Exited,
}

impl From<RunState> for AccRunState {
    fn from(s: RunState) -> Self {
        match s {
            RunState::Idle => Self::Idle,
            RunState::Working { progress } => Self::Working { progress },
            RunState::Blocked { kind } => Self::Blocked { kind: kind.into() },
            RunState::Done => Self::Done,
            RunState::Waiting => Self::Waiting,
            RunState::Error => Self::Error,
            RunState::Exited => Self::Exited,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccSessionState {
    pub state: AccRunState,
    pub message: Option<String>,
    pub source: AccStateSource,
    pub observed_at_ms: u64,
}

impl From<SessionState> for AccSessionState {
    fn from(s: SessionState) -> Self {
        Self {
            state: s.state.into(),
            message: s.message,
            source: s.source.into(),
            observed_at_ms: s.observed_at_ms,
        }
    }
}

/// Who decided whether a tool call runs, and why, as far as anyone says.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccApproval {
    pub approved_by: AccApprovedBy,
    /// The harness's own name for what made it decide (Antigravity's
    /// trigger type, such as `default_fallback`).
    pub trigger: Option<String>,
    /// The harness's permission mode it decided in (`auto`, `accept-edits`).
    pub mode: Option<String>,
}

impl From<Approval> for AccApproval {
    fn from(a: Approval) -> Self {
        Self {
            approved_by: a.approved_by.into(),
            trigger: a.trigger,
            mode: a.mode,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccPermissionOption {
    pub id: String,
    pub label: String,
    /// What it does, when the harness says.
    pub kind: Option<AccPermissionOptionKind>,
}

impl From<PermissionOption> for AccPermissionOption {
    fn from(o: PermissionOption) -> Self {
        Self {
            id: o.id,
            label: o.label,
            kind: o.kind.map(Into::into),
        }
    }
}

/// One way the agent offers to log in; run it with `AccCommand::Authenticate`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccAuthMethod {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// A login command to run in a terminal on the agent's host first.
    pub terminal: Option<AccTerminalAuth>,
}

/// A command that logs in interactively, to run in a terminal.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccTerminalAuth {
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub label: Option<String>,
}

impl From<AuthMethod> for AccAuthMethod {
    fn from(m: AuthMethod) -> Self {
        Self {
            id: m.id,
            name: m.name,
            description: m.description,
            terminal: m.terminal.map(Into::into),
        }
    }
}

impl From<TerminalAuth> for AccTerminalAuth {
    fn from(t: TerminalAuth) -> Self {
        Self {
            command: t.command,
            args: t.args,
            env: t.env.into_iter().collect(),
            label: t.label,
        }
    }
}

/// A request the harness is waiting on the user for.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccPermission {
    pub request_id: String,
    pub title: String,
    pub options: Vec<AccPermissionOption>,
    /// `Question`: options are suggestions and any text is a valid answer.
    pub kind: AccBlockKind,
    /// The tool item this request is about.
    pub item_id: Option<String>,
    /// The tool call to approve, typed; none for questions.
    pub detail: Option<AccItemDetail>,
    /// The harness's own tool input or request parameters as JSON (empty
    /// when none); a question's questions.
    pub native_json: String,
    /// Who the harness says decides it (`User` when its auto review
    /// escalated the call), when it says.
    #[uniffi(default = None)]
    pub approval: Option<AccApproval>,
    /// The harness says the call only reads (Copilot's read-only shell
    /// commands); a `read_only` policy rule can allow these.
    #[uniffi(default = false)]
    pub read_only: bool,
}

impl From<Permission> for AccPermission {
    fn from(p: Permission) -> Self {
        Self {
            request_id: p.request_id,
            title: p.title,
            options: p.options.into_iter().map(Into::into).collect(),
            kind: p.kind.into(),
            item_id: p.item_id,
            detail: p.detail.map(Into::into),
            native_json: json(&p.native),
            approval: p.approval.map(Into::into),
            read_only: p.read_only,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, uniffi::Record)]
pub struct AccUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub context_used: Option<u64>,
    pub context_window: Option<u64>,
    /// A running total in a unit other than US dollars (Copilot's AI
    /// Credits), never added to `cost_usd`.
    pub other_cost: Option<AccCost>,
}

/// An amount in the harness's own unit: an ISO 4217 code or its own name.
#[derive(Debug, Clone, Default, PartialEq, uniffi::Record)]
pub struct AccCost {
    pub amount: f64,
    pub currency: String,
}

impl From<Usage> for AccUsage {
    fn from(u: Usage) -> Self {
        Self {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cache_read_tokens: u.cache_read_tokens,
            cache_write_tokens: u.cache_write_tokens,
            cost_usd: u.cost_usd,
            context_used: u.context_used,
            context_window: u.context_window,
            other_cost: u.other_cost.map(|c| AccCost {
                amount: c.amount,
                currency: c.currency,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccQuotaWindow {
    pub id: String,
    pub used_percent: Option<f64>,
    pub window_minutes: Option<u64>,
    pub resets_at: Option<u64>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccQuota {
    pub account: Option<String>,
    pub plan: Option<String>,
    pub windows: Vec<AccQuotaWindow>,
}

impl From<Quota> for AccQuota {
    fn from(q: Quota) -> Self {
        Self {
            account: q.account,
            plan: q.plan,
            windows: q
                .windows
                .into_iter()
                .map(|w: QuotaWindow| AccQuotaWindow {
                    id: w.id,
                    used_percent: w.used_percent,
                    window_minutes: w.window_minutes,
                    resets_at: w.resets_at,
                    status: w.status,
                })
                .collect(),
        }
    }
}

impl From<AccQuota> for Quota {
    fn from(q: AccQuota) -> Self {
        Self {
            account: q.account,
            plan: q.plan,
            windows: q
                .windows
                .into_iter()
                .map(|w| QuotaWindow {
                    id: w.id,
                    used_percent: w.used_percent,
                    window_minutes: w.window_minutes,
                    resets_at: w.resets_at,
                    status: w.status,
                })
                .collect(),
        }
    }
}

/// One thing that happened in a session.
#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum AccEvent {
    SessionStarted {
        harness: AccHarness,
        native_id: String,
        model: Option<String>,
    },
    StateChanged {
        state: AccSessionState,
    },
    /// An item began; `detail` is what it is so far.
    ItemStarted {
        id: String,
        kind: AccItemKind,
        /// The `Subagent` item this one runs inside, for child conversations.
        parent: Option<String>,
        detail: AccItemDetail,
        /// When the harness says the item began, in milliseconds since the
        /// Unix epoch; absent where it doesn't time items.
        started_at_ms: Option<u64>,
        /// The harness's own JSON for this frame; for debugging only.
        native_json: String,
    },
    ItemDelta {
        id: String,
        text: String,
    },
    /// `detail` replaces the item's previous detail whole.
    ItemUpdated {
        id: String,
        detail: AccItemDetail,
        native_json: String,
    },
    /// `detail` replaces the item's previous detail whole.
    ItemCompleted {
        id: String,
        status: AccItemStatus,
        detail: AccItemDetail,
        /// When the harness says the item finished, in milliseconds since
        /// the Unix epoch; absent where it doesn't time items.
        completed_at_ms: Option<u64>,
        native_json: String,
    },
    PermissionRequested {
        permission: AccPermission,
    },
    /// Who decided whether a tool item runs without asking; becomes the
    /// item's `approval`.
    ItemApproval {
        id: String,
        approval: AccApproval,
    },
    /// The agent needs a login before the session opens (the state is
    /// blocked on auth); answer with `AccCommand::Authenticate`.
    AuthRequired {
        message: String,
        methods: Vec<AccAuthMethod>,
    },
    PermissionResolved {
        request_id: String,
    },
    Usage {
        usage: AccUsage,
    },
    Quota {
        quota: AccQuota,
    },
    /// The harness named or renamed the session.
    TitleChanged {
        title: String,
    },
    CommandsChanged,
    OptionsChanged,
    Notice {
        message: String,
    },
    /// A dialog to draw; replaces an open panel with the same id.
    Panel {
        panel: AccPanel,
    },
    /// The agent's to-do list; replaces the previous one with the same
    /// `id` and `parent` (the main conversation's, or a subagent's).
    Plan {
        plan: AccPlan,
    },
    /// The plan with this id was cancelled; only sent for a known plan.
    PlanRemoved {
        id: String,
    },
    /// The goal the agent works toward across turns; `None` clears it.
    Goal {
        goal: Option<AccGoal>,
    },
    /// The turn's aggregated unified diff so far; replaces the previous one.
    TurnDiff {
        turn_id: Option<String>,
        diff: String,
    },
    TurnCompleted,
    Exited {
        code: Option<i32>,
    },
    Unrecognized {
        raw: String,
    },
    Native {
        kind: String,
        payload_json: String,
    },
}

impl From<Event> for AccEvent {
    fn from(e: Event) -> Self {
        match e {
            Event::SessionStarted {
                harness,
                native_id,
                model,
            } => Self::SessionStarted {
                harness: harness.into(),
                native_id,
                model,
            },
            Event::StateChanged(s) => Self::StateChanged { state: s.into() },
            Event::ItemStarted {
                id,
                kind,
                parent,
                detail,
                started_at_ms,
                native,
            } => Self::ItemStarted {
                id,
                kind: kind.into(),
                parent,
                detail: detail.into(),
                started_at_ms,
                native_json: json(&native),
            },
            Event::ItemDelta { id, text } => Self::ItemDelta { id, text },
            Event::ItemUpdated { id, detail, native } => Self::ItemUpdated {
                id,
                detail: detail.into(),
                native_json: json(&native),
            },
            Event::ItemCompleted {
                id,
                status,
                detail,
                completed_at_ms,
                native,
            } => Self::ItemCompleted {
                id,
                status: status.into(),
                detail: detail.into(),
                completed_at_ms,
                native_json: json(&native),
            },
            Event::PermissionRequested {
                request_id,
                title,
                options,
                kind,
                item_id,
                detail,
                native,
                approval,
                read_only,
            } => Self::PermissionRequested {
                permission: Permission {
                    request_id,
                    title,
                    options,
                    kind,
                    item_id,
                    detail,
                    native,
                    approval,
                    read_only,
                }
                .into(),
            },
            Event::ItemApproval { id, approval } => Self::ItemApproval {
                id,
                approval: approval.into(),
            },
            Event::AuthRequired { message, methods } => Self::AuthRequired {
                message,
                methods: methods.into_iter().map(Into::into).collect(),
            },
            Event::PermissionResolved { request_id } => Self::PermissionResolved { request_id },
            Event::Usage(u) => Self::Usage { usage: u.into() },
            Event::Quota(q) => Self::Quota { quota: q.into() },
            Event::TitleChanged { title } => Self::TitleChanged { title },
            Event::CommandsChanged => Self::CommandsChanged,
            Event::OptionsChanged => Self::OptionsChanged,
            Event::Notice { message } => Self::Notice { message },
            Event::Panel(panel) => Self::Panel { panel: panel.into() },
            Event::Plan(plan) => Self::Plan { plan: plan.into() },
            Event::Goal { goal } => Self::Goal {
                goal: goal.map(Into::into),
            },
            Event::PlanRemoved { id } => Self::PlanRemoved { id },
            Event::TurnDiff { turn_id, diff } => Self::TurnDiff { turn_id, diff },
            Event::TurnCompleted => Self::TurnCompleted,
            Event::Exited { code } => Self::Exited { code },
            Event::Unrecognized { raw } => Self::Unrecognized { raw },
            Event::Native { kind, payload } => Self::Native {
                kind,
                payload_json: json(&payload),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccItemChange {
    Started { id: String },
    Delta { id: String, text: String },
    Updated { id: String },
    Completed { id: String },
}

impl From<ItemChange> for AccItemChange {
    fn from(c: ItemChange) -> Self {
        match c {
            ItemChange::Started { id } => Self::Started { id },
            ItemChange::Delta { id, text } => Self::Delta { id, text },
            ItemChange::Updated { id } => Self::Updated { id },
            ItemChange::Completed { id } => Self::Completed { id },
        }
    }
}

/// One event and what it changed in the transcript.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccUpdate {
    pub event: AccEvent,
    pub item: Option<AccItemChange>,
    /// History being replayed while attaching: don't notify about it.
    pub replay: bool,
    /// The event as JSON (a line of `acc run --json`), when the session
    /// was asked for it with `AccSession::set_event_json`; `None` otherwise.
    pub event_json: Option<String>,
}

impl From<Update> for AccUpdate {
    fn from(u: Update) -> Self {
        Self {
            event: u.event.into(),
            item: u.item.map(Into::into),
            replay: u.replay,
            event_json: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccDiffLine {
    pub tag: AccLineTag,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccHunk {
    /// 1-based; 0 when the position in the file is unknown.
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<AccDiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccFileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub kind: AccFileChangeKind,
    pub hunks: Vec<AccHunk>,
    pub added: u32,
    pub removed: u32,
}

impl From<FileDiff> for AccFileDiff {
    fn from(f: FileDiff) -> Self {
        Self {
            path: f.path,
            old_path: f.old_path,
            kind: f.kind.into(),
            hunks: f
                .hunks
                .into_iter()
                .map(|h: Hunk| AccHunk {
                    old_start: h.old_start,
                    old_lines: h.old_lines,
                    new_start: h.new_start,
                    new_lines: h.new_lines,
                    lines: h
                        .lines
                        .into_iter()
                        .map(|l: DiffLine| AccDiffLine {
                            tag: l.tag.into(),
                            text: l.text,
                        })
                        .collect(),
                })
                .collect(),
            added: f.added,
            removed: f.removed,
        }
    }
}

/// What an item is, the same shape on every harness. `tool` is the
/// harness's own name for the tool (`Bash`, `commandExecution`, `execute`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccItemDetail {
    /// A message or reasoning; the item's text is the content.
    Text,
    Tool {
        tool: String,
        kind: AccToolKind,
        /// One-line summary of what the tool acts on (path, pattern, URL...).
        title: String,
        /// The tool's arguments as JSON.
        input_json: String,
        output: Option<String>,
        /// Files the tool acts on.
        paths: Vec<String>,
        /// The latest status message of a call that is still running.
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
        files: Vec<AccFileDiff>,
    },
    /// A run of another agent. Its child conversation is `children(id)`.
    Subagent {
        tool: String,
        /// Agent type or name (Claude `subagent_type`, opencode agent, Codex nickname).
        agent: Option<String>,
        description: String,
        prompt: Option<String>,
        /// The harness's id for the child conversation.
        child: Option<String>,
        /// The harness's own status word (`running`, `completed`, ...).
        status: Option<String>,
        /// The final report, or the latest summary while it runs.
        output: Option<String>,
        model: Option<String>,
        /// It runs on after its turn ends, until it reports back.
        background: bool,
    },
}

impl From<ItemDetail> for AccItemDetail {
    fn from(d: ItemDetail) -> Self {
        match d {
            ItemDetail::Text => Self::Text,
            ItemDetail::Subagent {
                tool,
                agent,
                description,
                prompt,
                child,
                status,
                output,
                model,
                background,
            } => Self::Subagent {
                tool,
                agent,
                description,
                prompt,
                child,
                status,
                output,
                model,
                background,
            },
            ItemDetail::Tool {
                tool,
                kind,
                title,
                input,
                output,
                paths,
                progress,
            } => Self::Tool {
                tool,
                kind: kind.into(),
                title,
                input_json: json(&input),
                output,
                paths,
                progress,
            },
            ItemDetail::Command {
                tool,
                command,
                cwd,
                output,
                exit_code,
            } => Self::Command {
                tool,
                command,
                cwd,
                output,
                exit_code,
            },
            ItemDetail::FileChange { tool, files } => Self::FileChange {
                tool,
                files: files.into_iter().map(Into::into).collect(),
            },
        }
    }
}

/// One message, reasoning block, tool call, command or file change.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccItem {
    pub id: String,
    pub kind: AccItemKind,
    pub status: AccItemStatus,
    pub text: String,
    pub detail: AccItemDetail,
    /// The harness's own JSON, every frame merged; for debugging only.
    pub native_json: String,
    pub parent: Option<String>,
    pub seq: u64,
    /// When the harness says the item began, ms since the Unix epoch.
    pub started_at_ms: Option<u64>,
    /// When the harness says the item finished, ms since the Unix epoch.
    pub completed_at_ms: Option<u64>,
    /// The session log's length once the line that began the item was read,
    /// to place it among `AccCheckpoint`s.
    #[uniffi(default = None)]
    pub log_offset: Option<u64>,
    /// Who decided whether this tool call runs without asking, when anyone
    /// says (see `AccEvent::ItemApproval`).
    #[uniffi(default = None)]
    pub approval: Option<AccApproval>,
}

pub fn item(i: &Item) -> AccItem {
    AccItem {
        id: i.id.clone(),
        kind: i.kind.into(),
        status: i.status.into(),
        text: i.text.clone(),
        detail: i.detail.clone().into(),
        native_json: json(&i.native),
        parent: i.parent.clone(),
        seq: i.seq,
        started_at_ms: i.started_at_ms,
        completed_at_ms: i.completed_at_ms,
        log_offset: i.log_offset,
        approval: i.approval.clone().map(Into::into),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccOptionDef {
    pub id: AccOptionId,
    pub values: Vec<String>,
    pub current: Option<String>,
    pub apply: AccApply,
}

impl From<&OptionDef> for AccOptionDef {
    fn from(o: &OptionDef) -> Self {
        Self {
            id: o.id.into(),
            values: o.values.clone(),
            current: o.current.clone(),
            apply: o.apply.into(),
        }
    }
}

/// One entry in a session's command palette.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccCommandEntry {
    pub name: String,
    pub description: String,
    pub arg_hint: Option<String>,
    pub source: AccCommandSource,
    /// How it runs: `text`, `rpc`, `endpoint`, `skill` or `terminal`
    /// (only the harness's own TUI can run it).
    pub exec: String,
    /// What to ask for first; the answer is `Invoke`'s `args`.
    pub input: AccCommandInput,
}

/// What a palette entry needs from the user.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccCommandInput {
    /// Free text as `arg_hint` describes it, or nothing.
    None,
    /// A value of this option, picked from `options()`.
    Option { id: AccOptionId },
    /// One of these values.
    Choice { choices: Vec<AccChoice>, required: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccChoice {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

impl From<&Choice> for AccChoice {
    fn from(c: &Choice) -> Self {
        Self {
            value: c.value.clone(),
            label: c.label.clone(),
            description: c.description.clone(),
        }
    }
}

impl From<&CommandInput> for AccCommandInput {
    fn from(i: &CommandInput) -> Self {
        match i {
            CommandInput::None => Self::None,
            CommandInput::Option { id } => Self::Option { id: (*id).into() },
            CommandInput::Choice { choices, required } => Self::Choice {
                choices: choices.iter().map(Into::into).collect(),
                required: *required,
            },
        }
    }
}

/// A dialog's content: sections of rows, each with optional actions.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccPanel {
    /// The palette entry it answers, e.g. `mcp`.
    pub id: String,
    pub title: String,
    pub sections: Vec<AccPanelSection>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccPanelSection {
    pub title: Option<String>,
    pub rows: Vec<AccPanelRow>,
    pub actions: Vec<AccPanelAction>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccPanelRow {
    pub label: String,
    pub value: Option<String>,
    pub detail: Option<String>,
    pub actions: Vec<AccPanelAction>,
}

/// A button: send `AccCommand::Invoke { name: command, args }`. With
/// `prompt`, ask for text first and append it to `args` after a space.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccPanelAction {
    pub label: String,
    pub command: String,
    pub args: String,
    pub prompt: Option<String>,
    pub destructive: bool,
}

impl From<PanelAction> for AccPanelAction {
    fn from(a: PanelAction) -> Self {
        Self {
            label: a.label,
            command: a.command,
            args: a.args,
            prompt: a.prompt,
            destructive: a.destructive,
        }
    }
}

impl From<PanelRow> for AccPanelRow {
    fn from(r: PanelRow) -> Self {
        Self {
            label: r.label,
            value: r.value,
            detail: r.detail,
            actions: r.actions.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<PanelSection> for AccPanelSection {
    fn from(s: PanelSection) -> Self {
        Self {
            title: s.title,
            rows: s.rows.into_iter().map(Into::into).collect(),
            actions: s.actions.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<Panel> for AccPanel {
    fn from(p: Panel) -> Self {
        Self {
            id: p.id,
            title: p.title,
            sections: p.sections.into_iter().map(Into::into).collect(),
        }
    }
}

/// The agent's to-do list, whole: entries, or a Markdown document.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccPlan {
    /// Which plan this is, when the harness keeps several (ACP's `planId`).
    pub id: Option<String>,
    /// Empty when the plan is a Markdown document.
    pub entries: Vec<AccPlanEntry>,
    /// The whole plan as Markdown, instead of entries.
    pub markdown: Option<String>,
    /// The absolute path of the file holding a Markdown plan, if any.
    pub path: Option<String>,
    /// Why the plan is what it is, when the harness says (Codex).
    pub explanation: Option<String>,
    /// The `Subagent` item this plan belongs to; `None` for the main
    /// conversation's.
    pub parent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccPlanEntry {
    pub content: String,
    pub status: AccPlanStatus,
    pub priority: Option<AccPlanPriority>,
    /// The harness's id for the entry, where it has one (Claude's tasks).
    pub id: Option<String>,
    /// How the entry reads while in progress ("Running tests").
    pub active: Option<String>,
}

impl From<PlanEntry> for AccPlanEntry {
    fn from(e: PlanEntry) -> Self {
        Self {
            content: e.content,
            status: e.status.into(),
            priority: e.priority.map(Into::into),
            id: e.id,
            active: e.active,
        }
    }
}

impl From<Plan> for AccPlan {
    fn from(p: Plan) -> Self {
        Self {
            id: p.id,
            entries: p.entries.into_iter().map(Into::into).collect(),
            markdown: p.markdown,
            path: p.path,
            explanation: p.explanation,
            parent: p.parent,
        }
    }
}

/// A goal the agent pursues across turns (Codex's thread goal).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccGoal {
    pub objective: String,
    pub status: AccGoalStatus,
    pub tokens_used: Option<u64>,
    pub token_budget: Option<u64>,
    pub time_used_s: Option<u64>,
}

impl From<Goal> for AccGoal {
    fn from(g: Goal) -> Self {
        Self {
            objective: g.objective,
            status: g.status.into(),
            tokens_used: g.tokens_used,
            token_budget: g.token_budget,
            time_used_s: g.time_used_s,
        }
    }
}

/// A plan's entries by status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct AccPlanCounts {
    pub completed: u32,
    pub in_progress: u32,
    pub total: u32,
}

impl From<PlanCounts> for AccPlanCounts {
    fn from(c: PlanCounts) -> Self {
        Self {
            completed: c.completed,
            in_progress: c.in_progress,
            total: c.total,
        }
    }
}

/// The newest running item of the main conversation, in a line.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccCurrentItem {
    pub id: String,
    pub kind: AccItemKind,
    pub label: String,
}

impl From<CurrentItem> for AccCurrentItem {
    fn from(c: CurrentItem) -> Self {
        Self {
            id: c.id,
            kind: c.kind.into(),
            label: c.label,
        }
    }
}

/// What the session is doing, on every harness.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccActivity {
    pub turns: u32,
    /// Tool calls, commands, file changes and subagent runs that finished.
    pub items_completed: u32,
    pub items_failed: u32,
    pub current: Option<AccCurrentItem>,
    /// When the running turn began (ms since the Unix epoch); `None` between turns.
    pub turn_started_ms: Option<u64>,
    /// When the session last did anything (ms since the Unix epoch).
    pub last_activity_ms: Option<u64>,
}

impl From<Activity> for AccActivity {
    fn from(a: Activity) -> Self {
        Self {
            turns: a.turns,
            items_completed: a.items_completed,
            items_failed: a.items_failed,
            current: a.current.map(Into::into),
            turn_started_ms: a.turn_started_ms,
            last_activity_ms: a.last_activity_ms,
        }
    }
}

/// Where the agent is in its work: plans, goal and activity.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccProgress {
    pub goal: Option<AccGoal>,
    /// The main conversation's to-do list.
    pub plan: Option<AccPlan>,
    /// Each running subagent's to-do list, by its `Subagent` item id.
    pub subagent_plans: HashMap<String, AccPlan>,
    pub activity: AccActivity,
    /// The main plan's entries by status.
    pub counts: Option<AccPlanCounts>,
    /// How much of the main plan is done, 0–100.
    pub percent: Option<u8>,
    /// The main plan's entry in progress, else the first pending one.
    pub current_step: Option<AccPlanEntry>,
}

impl From<&Progress> for AccProgress {
    fn from(p: &Progress) -> Self {
        Self {
            goal: p.goal.clone().map(Into::into),
            plan: p.plan.clone().map(Into::into),
            subagent_plans: p
                .subagent_plans
                .iter()
                .map(|(k, v)| (k.clone(), v.clone().into()))
                .collect(),
            activity: p.activity.clone().into(),
            counts: p.counts().map(Into::into),
            percent: p.percent(),
            current_step: p.current_step().cloned().map(Into::into),
        }
    }
}

impl From<&CommandEntry> for AccCommandEntry {
    fn from(c: &CommandEntry) -> Self {
        Self {
            name: c.name.clone(),
            description: c.description.clone(),
            arg_hint: c.arg_hint.clone(),
            source: c.source.into(),
            exec: match c.exec {
                CmdExec::Text => "text",
                CmdExec::Rpc { .. } => "rpc",
                CmdExec::Endpoint { .. } => "endpoint",
                CmdExec::SkillItem => "skill",
                CmdExec::Terminal => "terminal",
            }
            .to_owned(),
            input: (&c.input).into(),
        }
    }
}

/// An image sent with a prompt: raw bytes and their type (`image/png`,
/// `image/jpeg`, `image/gif`, `image/webp`). At most 5 MiB each and 10 MiB per
/// prompt, else `AccError::AttachmentRejected`; resize larger photos first.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccAttachment {
    pub media_type: String,
    pub data: Vec<u8>,
}

impl From<AccAttachment> for Attachment {
    fn from(a: AccAttachment) -> Self {
        Attachment::from_bytes(a.media_type, &a.data)
    }
}

impl From<Attachment> for AccAttachment {
    fn from(a: Attachment) -> Self {
        Self {
            data: a.bytes(),
            media_type: a.media_type,
        }
    }
}

/// Commands ACC offers on every harness.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccCommand {
    Prompt {
        text: String,
        /// Images sent with the text (see [`AccAttachment`]).
        attachments: Vec<AccAttachment>,
        /// Relayed rather than typed by the user (another session, a script,
        /// a fan-in). Claude gets it as `isSynthetic`; other harnesses ignore it.
        #[uniffi(default = false)]
        synthetic: bool,
    },
    Interrupt,
    Compact {
        hint: Option<String>,
    },
    New,
    Fork,
    Rename {
        name: String,
    },
    Review,
    Shell {
        command: String,
    },
    SetOption {
        id: AccOptionId,
        value: String,
    },
    AnswerPermission {
        request_id: String,
        option_id: String,
    },
    /// Runs a palette entry by name.
    Invoke {
        name: String,
        args: String,
    },
    /// Logs in with one of `AccEvent::AuthRequired`'s methods (ACP agents).
    Authenticate {
        method_id: String,
    },
    Refresh,
    /// Continue the conversation in another harness on the same directory:
    /// answered with `AccOutbound.Relaunch`, primed with the conversation so
    /// far and `prompt` as the user's next message.
    Handoff {
        harness: AccHarness,
        prompt: Option<String>,
    },
    /// Continue in the same harness under another account profile (`None`:
    /// its default login): answered with `AccOutbound.Relaunch`, resuming
    /// the harness's own session where it can.
    SwitchAccount {
        account: Option<String>,
    },
}

impl From<AccCommand> for Command {
    fn from(c: AccCommand) -> Self {
        match c {
            AccCommand::Prompt {
                text,
                attachments,
                synthetic,
            } => Command::Prompt {
                synthetic,
                text,
                attachments: attachments.into_iter().map(Into::into).collect(),
            },
            AccCommand::Interrupt => Command::Interrupt,
            AccCommand::Compact { hint } => Command::Compact { hint },
            AccCommand::New => Command::New,
            AccCommand::Fork => Command::Fork,
            AccCommand::Rename { name } => Command::Rename { name },
            AccCommand::Review => Command::Review,
            AccCommand::Shell { command } => Command::Shell { command },
            AccCommand::SetOption { id, value } => Command::SetOption { id: id.into(), value },
            AccCommand::AnswerPermission {
                request_id,
                option_id,
            } => Command::AnswerPermission {
                request_id,
                option_id,
            },
            AccCommand::Invoke { name, args } => Command::Invoke { name, args },
            AccCommand::Authenticate { method_id } => Command::Authenticate { method_id },
            AccCommand::Refresh => Command::Refresh,
            AccCommand::Handoff { harness, prompt } => Command::Handoff {
                harness: harness.into(),
                prompt,
            },
            AccCommand::SwitchAccount { account } => Command::SwitchAccount { account },
        }
    }
}

/// A POSIX `sh` script to run on the host over an SSH exec channel, with
/// bytes to write to its stdin before closing it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccExec {
    pub script: String,
    pub stdin: Vec<u8>,
}

impl From<Exec> for AccExec {
    fn from(e: Exec) -> Self {
        Self {
            script: e.script,
            stdin: e.stdin,
        }
    }
}

impl AccExec {
    pub fn script(script: String) -> Self {
        Self {
            script,
            stdin: Vec::new(),
        }
    }
}

/// How to start a harness other than plainly: the wrapper's argv up to the
/// harness (a `bwrap` sandbox, `env`, ...), the harness executable as the
/// wrapper runs it, and flags to add.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccLauncher {
    pub prefix: Vec<String>,
    pub program: Option<String>,
    pub args: Vec<String>,
}

impl From<Launcher> for AccLauncher {
    fn from(l: Launcher) -> Self {
        Self {
            prefix: l.prefix,
            program: l.program,
            args: l.args,
        }
    }
}

impl From<AccLauncher> for Launcher {
    fn from(l: AccLauncher) -> Self {
        Self {
            prefix: l.prefix,
            program: l.program,
            args: l.args,
        }
    }
}

/// How much of the workspace a sandboxed session may change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AccSandboxPreset {
    /// The working directory and its repository are writable.
    Workspace,
    /// Only the harness's state, temporary directories and caches are.
    ReadOnly,
}

/// What a sandboxed session may do; the defaults are the opinionated
/// preset (workspace writable, credentials hidden).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccSandbox {
    /// `None` is `Workspace`.
    #[uniffi(default = None)]
    pub preset: Option<AccSandboxPreset>,
    /// Extra writable paths, absolute or `~/...`.
    #[uniffi(default = [])]
    pub write: Vec<String>,
    /// Extra unreadable paths, absolute or `~/...`.
    #[uniffi(default = [])]
    pub hide: Vec<String>,
    /// Leave `~/.ssh`, `~/.aws` and the other credentials readable.
    #[uniffi(default = false)]
    pub show_credentials: bool,
}

impl From<AccSandbox> for Sandbox {
    fn from(s: AccSandbox) -> Self {
        Self {
            preset: match s.preset {
                None | Some(AccSandboxPreset::Workspace) => Preset::Workspace,
                Some(AccSandboxPreset::ReadOnly) => Preset::ReadOnly,
            },
            write: s.write,
            hide: s.hide,
            show_credentials: s.show_credentials,
        }
    }
}

impl From<Sandbox> for AccSandbox {
    fn from(s: Sandbox) -> Self {
        Self {
            preset: Some(match s.preset {
                Preset::Workspace => AccSandboxPreset::Workspace,
                Preset::ReadOnly => AccSandboxPreset::ReadOnly,
            }),
            write: s.write,
            hide: s.hide,
            show_credentials: s.show_credentials,
        }
    }
}

/// The paths a sandbox resolves to for one harness (`sandbox_rules`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccSandboxRules {
    /// The working directory and its git directory are writable.
    pub workspace: bool,
    pub write: Vec<String>,
    pub hide: Vec<String>,
    /// Readable paths inside hidden ones.
    pub show: Vec<String>,
    /// Harness flags added under Seatbelt (macOS), which can't nest.
    pub seatbelt_args: Vec<String>,
    /// The subcommand `seatbelt_args` go before; otherwise they go last.
    pub seatbelt_before: Option<String>,
    /// A host that can't apply the rules doesn't start the harness.
    #[uniffi(default = false)]
    pub required: bool,
}

impl From<Rules> for AccSandboxRules {
    fn from(r: Rules) -> Self {
        Self {
            workspace: r.workspace,
            write: r.write,
            hide: r.hide,
            show: r.show,
            seatbelt_args: r.seatbelt_args,
            seatbelt_before: r.seatbelt_before,
            required: r.required,
        }
    }
}

impl From<AccSandboxRules> for Rules {
    fn from(r: AccSandboxRules) -> Self {
        Self {
            workspace: r.workspace,
            write: r.write,
            hide: r.hide,
            show: r.show,
            seatbelt_args: r.seatbelt_args,
            seatbelt_before: r.seatbelt_before,
            required: r.required,
        }
    }
}

/// What the host's sandbox did when the session started.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccSandboxApplied {
    /// macOS `sandbox-exec`.
    Seatbelt,
    /// Linux bubblewrap.
    Bwrap,
    /// The harness runs unconfined.
    None { reason: String },
}

impl From<Applied> for AccSandboxApplied {
    fn from(a: Applied) -> Self {
        match a {
            Applied::Seatbelt => Self::Seatbelt,
            Applied::Bwrap => Self::Bwrap,
            Applied::None { reason } => Self::None { reason },
        }
    }
}

/// Whether a host can sandbox sessions (`parse_sandbox_probe`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccSandboxSupport {
    /// `uname -s`.
    pub os: String,
    pub applied: AccSandboxApplied,
}

impl From<Support> for AccSandboxSupport {
    fn from(s: Support) -> Self {
        Self {
            os: s.os,
            applied: s.applied.into(),
        }
    }
}

/// What to start.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccLaunchRequest {
    pub harness: AccHarness,
    /// Absolute for Cursor, Copilot and opencode (see `resolve_dir_exec`).
    pub cwd: String,
    pub model: Option<String>,
    /// Permission / yolo mode: Claude mode, Codex profile or approval policy,
    /// Cursor `yolo`/`auto-review`, opencode `auto`, Copilot `allow_all`.
    pub permission: Option<String>,
    /// Agent persona to start with (Copilot `--agent`); other harnesses
    /// ignore it.
    #[uniffi(default = None)]
    pub agent: Option<String>,
    pub resume: Option<String>,
    pub fork: bool,
    pub title: Option<String>,
    pub prompt: Option<String>,
    /// Images sent with `prompt`.
    #[uniffi(default = [])]
    pub attachments: Vec<AccAttachment>,
    pub parent: Option<String>,
    pub replaces_parent: bool,
    /// Notes kept with the session in `spec.json` and carried over to
    /// relaunches (where it came from, say).
    #[uniffi(default)]
    pub labels: HashMap<String, String>,
    /// Start inside a wrapper (sandbox), from another executable or with
    /// extra flags.
    #[uniffi(default = None)]
    pub launcher: Option<AccLauncher>,
    /// The git worktree `cwd` is in (from `worktree_add_exec`).
    #[uniffi(default = None)]
    pub worktree: Option<String>,
    /// Confine the harness; `None` runs it unconfined.
    #[uniffi(default = None)]
    pub sandbox: Option<AccSandbox>,
    /// With `sandbox`: a host that can't apply it fails the launch
    /// (`EXIT_NO_SANDBOX`) instead of running the harness unconfined.
    #[uniffi(default = false)]
    pub require_sandbox: bool,
    /// Claude: deny tool calls that would wait on a permission prompt
    /// instead of asking, for unattended sessions.
    #[uniffi(default = false)]
    pub deny_instead_of_prompting: bool,
    /// Instructions appended to the harness's own system prompt (Claude,
    /// pi, Codex, and ACP agents that advertise it).
    #[uniffi(default = None)]
    pub system_prompt: Option<String>,
    /// Ask the agent to keep a to-do list (one sentence after the system
    /// prompt; Claude also gets its task tools allowed). Skipped with a
    /// notice on an ACP agent that can't take a system prompt, and on pi.
    #[uniffi(default = false)]
    pub ask_for_plan: bool,
    /// MCP servers for this session only, next to the harness's own (Claude,
    /// Codex, ACP agents; pi can't take them).
    #[uniffi(default = [])]
    pub mcp_servers: Vec<AccSessionMcpServer>,
    /// Spend cap for this session as the harness's own launch flag (Claude
    /// in USD, Copilot in credits); other harnesses can't take one.
    #[uniffi(default = None)]
    pub spend_cap: Option<AccSpendCap>,
    /// Snapshot the working tree at the edges of each turn.
    #[uniffi(default = false)]
    pub checkpoints: bool,
    /// The account profile to run under (`~/.acc/a/<harness>/<name>/`,
    /// see `accounts_profile_create_exec`); `None` for the default login.
    #[uniffi(default = None)]
    pub account: Option<String>,
    /// Set on `SwitchAccount`'s relaunch: Claude may resume a session
    /// another account started. Pass it back unchanged.
    #[uniffi(default = false)]
    pub allow_account_switch: bool,
}

/// A session's spend cap: `amount` above zero, in `unit`.
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Record)]
pub struct AccSpendCap {
    pub amount: f64,
    pub unit: AccSpendUnit,
}

/// What an `AccSpendCap` counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AccSpendUnit {
    Usd,
    /// The harness's own credits (Copilot AI credits).
    Credits,
}

impl From<AccSpendCap> for acc_core::session::SpendCap {
    fn from(c: AccSpendCap) -> Self {
        Self {
            amount: c.amount,
            unit: match c.unit {
                AccSpendUnit::Usd => acc_core::session::SpendUnit::Usd,
                AccSpendUnit::Credits => acc_core::session::SpendUnit::Credits,
            },
        }
    }
}

impl From<acc_core::session::SpendCap> for AccSpendCap {
    fn from(c: acc_core::session::SpendCap) -> Self {
        Self {
            amount: c.amount,
            unit: match c.unit {
                acc_core::session::SpendUnit::Usd => AccSpendUnit::Usd,
                acc_core::session::SpendUnit::Credits => AccSpendUnit::Credits,
            },
        }
    }
}

/// An MCP server for one session: stdio (`command`, `args`, `env`) or HTTP
/// (`url`, `headers`; Claude, Codex, and ACP agents that advertise
/// `mcpCapabilities.http`), exactly one of `command` and `url`. `name` is 1-64 of `A-Z a-z 0-9 _ -`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccSessionMcpServer {
    pub name: String,
    /// Empty for an HTTP server.
    #[uniffi(default = "")]
    pub command: String,
    #[uniffi(default = [])]
    pub args: Vec<String>,
    #[uniffi(default)]
    pub env: HashMap<String, String>,
    #[uniffi(default = None)]
    pub url: Option<String>,
    #[uniffi(default)]
    pub headers: HashMap<String, String>,
}

impl From<AccSessionMcpServer> for acc_core::session::SessionMcpServer {
    fn from(s: AccSessionMcpServer) -> Self {
        Self {
            name: s.name,
            command: s.command,
            args: s.args,
            env: s.env.into_iter().collect(),
            url: s.url,
            headers: s.headers.into_iter().collect(),
        }
    }
}

impl From<acc_core::session::SessionMcpServer> for AccSessionMcpServer {
    fn from(s: acc_core::session::SessionMcpServer) -> Self {
        Self {
            name: s.name,
            command: s.command,
            args: s.args,
            env: s.env.into_iter().collect(),
            url: s.url,
            headers: s.headers.into_iter().collect(),
        }
    }
}

impl From<AccLaunchRequest> for LaunchRequest {
    fn from(r: AccLaunchRequest) -> Self {
        Self {
            harness: Some(r.harness.into()),
            cwd: r.cwd,
            model: r.model,
            permission: r.permission,
            agent: r.agent,
            resume: r.resume,
            fork: r.fork,
            title: r.title,
            prompt: r.prompt,
            attachments: r.attachments.into_iter().map(Into::into).collect(),
            parent: r.parent,
            replaces_parent: r.replaces_parent,
            labels: r.labels.into_iter().collect(),
            launcher: r.launcher.map(Into::into),
            worktree: r.worktree,
            sandbox: r.sandbox.map(Into::into),
            require_sandbox: r.require_sandbox,
            deny_instead_of_prompting: r.deny_instead_of_prompting,
            system_prompt: r.system_prompt,
            ask_for_plan: r.ask_for_plan,
            mcp_servers: r.mcp_servers.into_iter().map(Into::into).collect(),
            spend_cap: r.spend_cap.map(Into::into),
            checkpoints: r.checkpoints,
            account: r.account,
            allow_account_switch: r.allow_account_switch,
        }
    }
}

impl From<LaunchRequest> for AccLaunchRequest {
    fn from(r: LaunchRequest) -> Self {
        Self {
            harness: r.harness.unwrap_or(Harness::Claude).into(),
            cwd: r.cwd,
            model: r.model,
            permission: r.permission,
            agent: r.agent,
            resume: r.resume,
            fork: r.fork,
            title: r.title,
            prompt: r.prompt,
            attachments: r.attachments.into_iter().map(Into::into).collect(),
            parent: r.parent,
            replaces_parent: r.replaces_parent,
            labels: r.labels.into_iter().collect(),
            launcher: r.launcher.map(Into::into),
            worktree: r.worktree,
            sandbox: r.sandbox.map(Into::into),
            require_sandbox: r.require_sandbox,
            deny_instead_of_prompting: r.deny_instead_of_prompting,
            system_prompt: r.system_prompt,
            ask_for_plan: r.ask_for_plan,
            mcp_servers: r.mcp_servers.into_iter().map(Into::into).collect(),
            spend_cap: r.spend_cap.map(Into::into),
            checkpoints: r.checkpoints,
            account: r.account,
            allow_account_switch: r.allow_account_switch,
        }
    }
}

/// A session's `spec.json`: what any client needs to attach.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccSessionSpec {
    pub id: String,
    pub harness: AccHarness,
    pub cwd: String,
    pub model: Option<String>,
    pub permission: Option<String>,
    /// See `AccLaunchRequest::agent`.
    pub agent: Option<String>,
    pub native_id: Option<String>,
    pub title: Option<String>,
    pub created_ms: u64,
    pub parent: Option<String>,
    /// See `AccLaunchRequest::labels`.
    pub labels: HashMap<String, String>,
    /// Set when the harness runs in a wrapper (sandbox).
    pub launcher: Option<AccLauncher>,
    /// The session's git worktree, when it has one.
    pub worktree: Option<String>,
    /// The sandbox the session asked for.
    pub sandbox: Option<AccSandbox>,
    /// See `AccLaunchRequest::deny_instead_of_prompting`.
    pub deny_instead_of_prompting: bool,
    /// See `AccLaunchRequest::checkpoints`.
    #[uniffi(default = false)]
    pub checkpoints: bool,
    /// See `AccLaunchRequest::ask_for_plan`.
    #[uniffi(default = false)]
    pub ask_for_plan: bool,
    /// See `AccLaunchRequest::system_prompt`.
    #[uniffi(default = None)]
    pub system_prompt: Option<String>,
    /// The account profile the session runs under.
    pub account: Option<String>,
    /// The full spec, to persist and pass back to `AccSession.attach`.
    pub json: String,
}

impl From<&SessionSpec> for AccSessionSpec {
    fn from(s: &SessionSpec) -> Self {
        Self {
            id: s.id.clone(),
            harness: s.harness.into(),
            cwd: s.cwd.clone(),
            model: s.model.clone(),
            permission: s.permission.clone(),
            agent: s.agent.clone(),
            native_id: s.native_id.clone(),
            title: s.title.clone(),
            created_ms: s.created_ms,
            parent: s.parent.clone(),
            labels: s.labels.clone().into_iter().collect(),
            launcher: s.launcher.clone().map(Into::into),
            worktree: s.worktree.clone(),
            sandbox: s.sandbox.clone().map(Into::into),
            deny_instead_of_prompting: s.deny_instead_of_prompting,
            checkpoints: s.checkpoints,
            ask_for_plan: s.ask_for_plan,
            system_prompt: s.system_prompt.clone(),
            account: s.account.clone(),
            json: s.to_json(),
        }
    }
}

// Built once per action; boxing a launch request isn't worth the churn.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum AccOutbound {
    /// Write these bytes with the session's `input_exec` (may be empty).
    Send { bytes: Vec<u8> },
    /// Launch this instead; stop this session first if `replaces_parent`.
    Relaunch { request: AccLaunchRequest },
}

impl From<Outbound> for AccOutbound {
    fn from(o: Outbound) -> Self {
        match o {
            Outbound::Send(bytes) => Self::Send { bytes },
            Outbound::Relaunch(r) => Self::Relaunch { request: r.into() },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccStatus {
    Alive {
        pid: u32,
        size: u64,
    },
    Exited {
        code: Option<i32>,
        size: u64,
    },
    /// Gone without recording an exit (the host rebooted): see
    /// `AccSession.revive`.
    Interrupted {
        size: u64,
    },
    Missing,
}

impl From<Status> for AccStatus {
    fn from(s: Status) -> Self {
        match s {
            Status::Alive { pid, size } => Self::Alive { pid, size },
            Status::Exited { code, size } => Self::Exited { code, size },
            Status::Interrupted { size } => Self::Interrupted { size },
            Status::Missing => Self::Missing,
        }
    }
}

/// A detached session found on a host.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccListing {
    pub id: String,
    pub status: AccStatus,
    /// Last log write, seconds since the Unix epoch.
    pub modified: Option<u64>,
    pub spec: Option<AccSessionSpec>,
}

impl From<Listing> for AccListing {
    fn from(l: Listing) -> Self {
        Self {
            spec: l
                .spec_json
                .as_deref()
                .and_then(SessionSpec::from_json)
                .map(|s| (&s).into()),
            id: l.id,
            status: l.status.into(),
            modified: l.modified,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccFeedPath {
    SessionLog {
        id: String,
    },
    SessionExit {
        id: String,
    },
    /// The events a follower (`AccSession.watch_exec`) recorded.
    SessionEvents {
        id: String,
    },
    /// Any file, such as a harness transcript (`~/` is expanded).
    File {
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccFeedEntry {
    pub key: String,
    pub path: AccFeedPath,
    pub offset: u64,
}

impl From<AccFeedEntry> for FeedEntry {
    fn from(e: AccFeedEntry) -> Self {
        Self {
            key: e.key,
            path: match e.path {
                AccFeedPath::SessionLog { id } => FeedPath::SessionLog(id),
                AccFeedPath::SessionExit { id } => FeedPath::SessionExit(id),
                AccFeedPath::SessionEvents { id } => FeedPath::SessionEvents(id),
                AccFeedPath::File { path } => FeedPath::File(path),
            },
            offset: e.offset,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccFeedLine {
    pub key: String,
    /// The line's bytes, newline included.
    pub bytes: Vec<u8>,
    /// File offset just past this line.
    pub offset: u64,
}

/// A harness installed on a host.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccAvailability {
    pub harness: AccHarness,
    pub path: String,
    pub version: Option<String>,
    pub compat: AccCompat,
}

impl From<Availability> for AccAvailability {
    fn from(a: Availability) -> Self {
        Self {
            harness: a.harness.into(),
            path: a.path,
            version: a.version,
            compat: a.compat.into(),
        }
    }
}

/// Tokens and cost spent.
#[derive(Debug, Clone, Default, PartialEq, uniffi::Record)]
pub struct AccSpend {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
    /// Cost in units other than US dollars (Copilot's AI Credits), one per
    /// unit; never part of `cost_usd`.
    pub other_costs: Vec<AccCost>,
}

impl From<Spend> for AccSpend {
    fn from(s: Spend) -> Self {
        Self {
            input_tokens: s.input_tokens,
            output_tokens: s.output_tokens,
            cache_read_tokens: s.cache_read_tokens,
            cache_write_tokens: s.cache_write_tokens,
            cost_usd: s.cost_usd,
            other_costs: s
                .other_costs
                .into_iter()
                .map(|(currency, amount)| AccCost { amount, currency })
                .collect(),
        }
    }
}

impl From<AccSpend> for Spend {
    fn from(s: AccSpend) -> Self {
        Self {
            input_tokens: s.input_tokens,
            output_tokens: s.output_tokens,
            cache_read_tokens: s.cache_read_tokens,
            cache_write_tokens: s.cache_write_tokens,
            cost_usd: s.cost_usd,
            other_costs: s
                .other_costs
                .into_iter()
                .map(|c| (c.currency, c.amount))
                .collect(),
        }
    }
}

/// What was spent in one quarter of an hour.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccBucket {
    /// Start of the window, ms since the Unix epoch.
    pub start_ms: u64,
    pub spend: AccSpend,
}

/// One session's usage for `roll_up_usage`. Keep these for sessions that
/// are gone, so the day's totals still count them.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccUsageRecord {
    pub session_id: String,
    pub harness: AccHarness,
    pub buckets: Vec<AccBucket>,
    pub quota: Option<AccQuota>,
    /// When the session reported `quota`, ms since the Unix epoch.
    pub quota_at_ms: Option<u64>,
    /// The account profile the session ran under.
    #[uniffi(default = None)]
    pub profile: Option<String>,
}

impl From<UsageRecord> for AccUsageRecord {
    fn from(r: UsageRecord) -> Self {
        Self {
            session_id: r.session_id,
            harness: r.harness.into(),
            buckets: r
                .buckets
                .into_iter()
                .map(|b| AccBucket {
                    start_ms: b.start_ms,
                    spend: b.spend.into(),
                })
                .collect(),
            quota: r.quota.map(Into::into),
            quota_at_ms: r.quota_at_ms,
            profile: r.profile,
        }
    }
}

impl From<AccUsageRecord> for UsageRecord {
    fn from(r: AccUsageRecord) -> Self {
        Self {
            session_id: r.session_id,
            harness: r.harness.into(),
            buckets: r
                .buckets
                .into_iter()
                .map(|b| Bucket {
                    start_ms: b.start_ms,
                    spend: b.spend.into(),
                })
                .collect(),
            quota: r.quota.map(Into::into),
            quota_at_ms: r.quota_at_ms,
            profile: r.profile,
        }
    }
}

/// Spending on one account (or plan, when the harness names no account).
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccAccountUsage {
    pub harness: AccHarness,
    /// The account profile its sessions ran under (`None`: default login).
    pub profile: Option<String>,
    pub account: Option<String>,
    pub plan: Option<String>,
    pub sessions: u32,
    pub spend: AccSpend,
    /// The newest reading of each quota window its sessions reported.
    pub quota: Option<AccQuota>,
}

impl From<AccountUsage> for AccAccountUsage {
    fn from(a: AccountUsage) -> Self {
        Self {
            harness: a.harness.into(),
            profile: a.profile,
            account: a.account,
            plan: a.plan,
            sessions: a.sessions,
            spend: a.spend.into(),
            quota: a.quota.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccHarnessSpend {
    pub harness: AccHarness,
    pub spend: AccSpend,
}

/// Spending on one local day.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccDayUsage {
    /// `YYYY-MM-DD`.
    pub date: String,
    pub spend: AccSpend,
    pub harnesses: Vec<AccHarnessSpend>,
}

impl From<DayUsage> for AccDayUsage {
    fn from(d: DayUsage) -> Self {
        Self {
            date: d.date,
            spend: d.spend.into(),
            harnesses: d
                .harnesses
                .into_iter()
                .map(|HarnessSpend { harness, spend }| AccHarnessSpend {
                    harness: harness.into(),
                    spend: spend.into(),
                })
                .collect(),
        }
    }
}

/// Spending across sessions.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccUsageRollup {
    pub total: AccSpend,
    pub accounts: Vec<AccAccountUsage>,
    /// Oldest first.
    pub days: Vec<AccDayUsage>,
}

impl From<UsageRollup> for AccUsageRollup {
    fn from(r: UsageRollup) -> Self {
        Self {
            total: r.total.into(),
            accounts: r.accounts.into_iter().map(Into::into).collect(),
            days: r.days.into_iter().map(Into::into).collect(),
        }
    }
}

/// One permission rule; every field given must match (see `AccSession.set_policy`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccPolicyRule {
    pub decision: AccDecision,
    /// The harness's tool name or `shell`, `edit`, `read`, `fetch`, `mcp`.
    pub tool: Option<String>,
    /// Glob over the files the tool acts on, relative to the session's directory.
    pub path: Option<String>,
    /// A shell command's start, in whole words.
    pub command: Option<String>,
    /// Matches only calls the harness marks read-only (Copilot's read-only
    /// shell commands). No harness's settings can say it.
    #[uniffi(default = false)]
    pub read_only: bool,
}

impl From<AccPolicyRule> for Rule {
    fn from(r: AccPolicyRule) -> Self {
        Self {
            decision: r.decision.into(),
            tool: r.tool,
            path: r.path,
            command: r.command,
            read_only: r.read_only,
        }
    }
}

/// The settings file with the rules added, as a script, and the rules the
/// harness has no way to say (their indexes).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccSettingsWrite {
    pub exec: AccExec,
    pub skipped: Vec<u32>,
}

/// What a session follower runs for every event, with the event's JSON
/// line on stdin.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccHook {
    /// A shell command on the host, with `ACC_SESSION` and `ACC_STATE` set.
    Command { command: String },
    /// Posted as JSON with `curl` (or `wget`).
    Webhook { url: String },
}

impl From<AccHook> for Hook {
    fn from(h: AccHook) -> Self {
        match h {
            AccHook::Command { command } => Hook::Command { command },
            AccHook::Webhook { url } => Hook::Webhook { url },
        }
    }
}

/// One event a session follower recorded while no client was connected.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccHostEvent {
    /// Seconds since the Unix epoch, by the host's clock.
    pub at: u64,
    pub session: String,
    pub state: AccHostState,
    pub kind: Option<AccBlockKind>,
    /// The tool, command or dialog title, when the log says.
    pub detail: Option<String>,
    pub code: Option<i32>,
    /// The session log's length at the time.
    pub offset: u64,
}

impl From<HostEvent> for AccHostEvent {
    fn from(e: HostEvent) -> Self {
        Self {
            at: e.at,
            session: e.session,
            state: e.state.into(),
            kind: e.kind.map(Into::into),
            detail: e.detail,
            code: e.code,
            offset: e.offset,
        }
    }
}

/// Why a checkpoint was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AccCheckpointKind {
    /// Before the first prompt.
    Baseline,
    /// A turn starts.
    Start,
    /// A turn ended.
    End,
    /// What a rewind replaced; restoring it undoes the rewind.
    PreRewind,
    /// The files as a rewind left them.
    Rewind,
}

/// Who took a checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AccCheckpointSource {
    /// Before a client's prompt was written: exact.
    Input,
    /// The host's follower, just after a marker in the log.
    Log,
    Rewind,
}

/// A snapshot of the session's working tree.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccCheckpoint {
    pub seq: u32,
    pub kind: AccCheckpointKind,
    pub source: AccCheckpointSource,
    pub at_ms: u64,
    /// Compare with `AccItem::log_offset`.
    pub log_offset: u64,
    pub commit: String,
    pub tree: String,
    /// The branch's commit then; empty before the first one.
    pub head: String,
    /// Untracked files left out for their size.
    pub skipped: u32,
}

impl From<acc_core::checkpoint::Checkpoint> for AccCheckpoint {
    fn from(c: acc_core::checkpoint::Checkpoint) -> Self {
        use acc_core::checkpoint::{CheckpointKind as K, CheckpointSource as S};
        Self {
            seq: c.seq,
            kind: match c.kind {
                K::Baseline => AccCheckpointKind::Baseline,
                K::Start => AccCheckpointKind::Start,
                K::End => AccCheckpointKind::End,
                K::PreRewind => AccCheckpointKind::PreRewind,
                K::Rewind => AccCheckpointKind::Rewind,
            },
            source: match c.source {
                S::Input => AccCheckpointSource::Input,
                S::Log => AccCheckpointSource::Log,
                S::Rewind => AccCheckpointSource::Rewind,
            },
            at_ms: c.at_ms,
            log_offset: c.log_offset,
            commit: c.commit,
            tree: c.tree,
            head: c.head,
            skipped: c.skipped,
        }
    }
}

/// What a rewind did.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccRestoreSummary {
    pub changed: u32,
    pub created: u32,
    pub deleted: u32,
    /// Restore this checkpoint to undo it.
    pub pre_rewind: u32,
    /// The branch moved since the checkpoint; only files were rewound.
    pub head_moved: bool,
    pub commits_since: u32,
}

impl From<acc_core::checkpoint::RestoreSummary> for AccRestoreSummary {
    fn from(s: acc_core::checkpoint::RestoreSummary) -> Self {
        Self {
            changed: s.changed,
            created: s.created,
            deleted: s.deleted,
            pre_rewind: s.pre_rewind,
            head_moved: s.head_moved,
            commits_since: s.commits_since,
        }
    }
}
