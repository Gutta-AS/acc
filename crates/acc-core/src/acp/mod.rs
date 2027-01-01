//! Agent Client Protocol driver: the baseline for Cursor (`agent acp`),
//! Copilot (`copilot --acp`) and opencode (`opencode acp`).
//!
//! ACP is JSON-RPC 2.0 over NDJSON on stdio. ACC is the *client*: it sends
//! `initialize`, opens a session (`session/new`, `session/load` or
//! `session/resume`), sends `session/prompt` per turn and answers the agent's
//! `session/request_permission` requests. Everything else arrives as
//! `session/update` notifications. Targets protocol version 1, checked
//! against the ACP schema 1.34, Cursor
//! 2026.10.22, Copilot 1.0.105 and opencode 2.2.5. Besides the stable
//! protocol it uses `configOptions`, session compaction, form elicitation
//! (questions), `$/cancel_request`, subagent sessions (`subagent_update`,
//! `session_message`, `session` tool call content), and, when the agent
//! offers them, `session/set_title`, `session/close` and the client system
//! prompt.
//!
//! Subagents arrive two ways. Agents that follow the stable subagent
//! sessions (schema 1.34) announce each child with `subagent_update` and
//! send its updates under the child's own session id. opencode instead
//! streams a child's updates under the parent's id, marked with
//! `_meta["opencode/child-session"]`; that path stays as the fallback.
//!
//! Several clients can share one detached agent (desktop and phone on the
//! same FIFO and log, see [`crate::detached`]). For that, request ids carry a
//! per-client tag and responses to other clients' requests are read by shape:
//! a `stopReason` ends the turn, `configOptions` update the options, and so on.
//!
//! A prompt during a turn steers it where the agent can take one: as
//! `_session/steering` when advertised (`_meta.steering.supported`), or for
//! Antigravity 1.5.31+ as a second `session/prompt`, whose reply ends the
//! turn.
//!
//! Copilot and Cursor push the session's name (`session_info_update`).
//! opencode names it too but only reports the name in `session/list`, so
//! after a turn the driver asks there until a name arrives.
//! A client joining a running agent uses [`Start::Attach`], which skips the
//! handshake and adopts the session it sees in the log.

mod commands;
mod elicitation;
mod helpers;
mod options;
mod subagents;

use helpers::{
    Injection, OPTION_COMMANDS, attachment_refs, auth_method, auth_methods_compat, auto_review, id_key,
    inject_system_prompt, is_final, native, normalize_permission, parse_commands, plan_update, prompt_blocks,
    push_prompt, push_usage, quota_reached, runs_in_background, static_builtins, strip_system_prompt,
    strip_tag, with_provider_detail, without_empty_input, yes,
};

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

pub use options::{ConfigOption, ConfigValue};
use options::{OptionState, Route, set_config_params};

pub use crate::harness::acp_launch_spec as launch_spec;

use crate::command::{
    Attachment, Command, CommandEntry, CommandInput, CommandSource, Exec, OptionDef, offer, offer_option,
};
use crate::driver::{Driver, DriverError};
use crate::event::{
    Approval, ApprovedBy, AuthMethod, Cost, Event, ItemId, ItemKind, PermissionOption, PermissionOptionKind,
    Plan, Usage,
};
use crate::harness::{Harness, LaunchSpec};
use crate::item::ItemFeed;
use crate::ndjson::{Frame, LineFramer};
use crate::session::SessionMcpServer;
use crate::state::{BlockKind, RunState, SessionState, StateSource};
use crate::wire::{line, one_line, str_at, title_at};

/// The ACP protocol version this driver speaks.
pub const PROTOCOL_VERSION: u64 = 1;

/// Largest single message accepted from the agent. `session/load` replays
/// and tool diffs can be large; anything bigger is dropped, not buffered.
const MAX_LINE: usize = 16 << 20;

/// JSON-RPC "method not found", sent for agent requests ACC doesn't serve.
const METHOD_NOT_FOUND: i64 = -32601;
/// Cap on updates held for a session that is still opening.
const MAX_EARLY: usize = 1024;
/// ACP "authentication required".
const AUTH_REQUIRED: i64 = -32000;
/// ACP "resource not found": a request for a session the agent doesn't
/// have. Antigravity sends it for `session/load` and `session/resume` from
/// 1.5.15 (earlier: -32603), and for `session/prompt`, `session/set_model`,
/// `session/set_mode` and `session/set_config_option` from 1.5.23
/// (earlier: -32602).
const RESOURCE_NOT_FOUND: i64 = -32002;
/// Ends the request id of every `session/prompt` (`acc-2-prompt`), and of no
/// other request. An error reply names only the id it answers, so this is
/// how [`crate::watch`] tells a failed turn from another failed request in
/// the log.
const PROMPT_ID_SUFFIX: &str = "-prompt";
/// ACP "quota exceeded" (unstable, the quotas-and-limits RFD): a plan or
/// usage limit is reached, not a passing rate limit. opencode sends it for
/// `session/prompt` from 2.6.7 (earlier: -32603).
const QUOTA_EXCEEDED: i64 = -32003;
/// How opencode titles a session it hasn't named yet (`New session - <ISO time>`).
const PLACEHOLDER_TITLE: &str = "New session - ";
/// How long the agent has to stay silent before a turn it started on its
/// own counts as finished. opencode 2.3 and Antigravity 1.5.10 run a turn
/// when a background shell, task or subagent wakes them after
/// `session/prompt` replied, and nothing ends that turn: no reply, no
/// usage, no update. A turn that turns out to go on just starts again.
pub const WOKEN_TURN_QUIET_MS: u64 = 30_000;

/// How the driver gets a session once the agent is up.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Start {
    /// `session/new` in the working directory.
    New,
    /// Reopen a session by the agent's own id: `session/load` when the agent
    /// supports it (replays history as updates), otherwise `session/resume`.
    Resume { session_id: String },
    /// Join an agent another client already initialized (a detached session
    /// being re-attached or shared). No handshake; the session is adopted
    /// from the traffic in the log.
    Attach,
}

/// Per-session settings for [`AcpDriver`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AcpConfig {
    /// Absolute working directory on the host (ACP requires absolute paths).
    pub cwd: String,
    pub start: Start,
    /// Prefix for this client's JSON-RPC ids. Must be unique among clients
    /// sharing one agent, and per connection, so replayed responses to an
    /// earlier connection are never mistaken for this one's.
    pub client_tag: String,
    /// Model passed on the command line (`--model`), for agents that only
    /// take it at spawn (Cursor) or to pick the first turn's model.
    pub model: Option<String>,
    /// Permission / yolo mode: Cursor `--yolo`/`--auto-review` at spawn,
    /// opencode `auto` live in-driver, or Copilot `allow_all` after the session opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    /// Client system prompt (`systemPrompt`, `append` mode) sent when the
    /// session opens, for agents that advertise it
    /// (`sessionCapabilities.systemPrompt`, or Antigravity's
    /// `_meta.antigravity.systemPrompt.append`). Other agents get it ahead
    /// of the text of a new session's first prompt instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// Ask the agent to keep a to-do list ([`crate::progress::ASK_FOR_PLAN`]),
    /// appended to the system prompt. An agent that can't take one is
    /// launched without it and a Notice says so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_for_plan: bool,
    /// MCP servers for this session only, sent as `mcpServers` whenever a
    /// session opens (new, load, resume, fork). HTTP ones need the agent to
    /// advertise `mcpCapabilities.http`; without it the session fails to
    /// open (and a new session or fork is refused) instead of running
    /// without them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<SessionMcpServer>,
    /// Agent persona passed at spawn (Copilot `--agent`): its prompt and
    /// tools apply from startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

impl AcpConfig {
    pub fn new(cwd: impl Into<String>, start: Start) -> Self {
        Self {
            cwd: cwd.into(),
            start,
            client_tag: "acc".into(),
            model: None,
            permission: None,
            system_prompt: None,
            ask_for_plan: false,
            mcp_servers: Vec::new(),
            agent: None,
        }
    }
}

/// How a prompt sent while a turn runs reaches that turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Steering {
    /// It doesn't: a second `session/prompt` is a turn of its own.
    #[default]
    None,
    /// As `_session/steering`, which the agent advertises with
    /// `_meta.steering.supported`.
    Request,
    /// As a second `session/prompt` (Antigravity 1.5.31+, which advertises
    /// nothing for it): the agent answers the earlier prompt at once with
    /// `end_turn` and no usage, and the later one's reply ends the turn.
    Prompt,
}

impl Steering {
    /// Also reads snapshots from before [`Steering::Prompt`], which kept
    /// whether steering was advertised as a bool.
    fn from_snapshot<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Advertised(bool),
            Steering(Steering),
        }
        Ok(match <Stored as serde::Deserialize>::deserialize(d)? {
            Stored::Advertised(true) => Self::Request,
            Stored::Advertised(false) => Self::None,
            Stored::Steering(s) => s,
        })
    }
}

/// What a request this client sent was for.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum Pending {
    Initialize,
    Authenticate,
    NewSession,
    Load {
        session_id: String,
    },
    Resume {
        session_id: String,
    },
    Fork,
    Prompt,
    /// A `session/prompt` another one steered (see [`Steering::Prompt`]):
    /// the agent replies to it at once, and the turn goes on under the later one.
    Superseded,
    /// `_session/steering`, with the prompt to send as a normal one if the
    /// turn had already ended.
    Steer {
        text: String,
        attachments: Vec<Attachment>,
    },
    SetConfig,
    SetMode {
        mode: String,
    },
    SetModel {
        model: String,
    },
    // `session/list`, for the active session's name.
    ListSessions,
    SetTitle {
        title: String,
    },
    Close,
}

/// Where the connection is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum Phase {
    Initializing,
    Opening,
    NeedsAuth,
    Ready,
    Failed,
}

/// A permission request the agent is waiting on.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PermissionWait {
    /// The agent's JSON-RPC id, echoed verbatim in the answer.
    rpc_id: Value,
    tool_call_id: Option<String>,
    option_ids: Vec<String>,
    /// The `requestedSchema` of a form elicitation (a question), answered
    /// with an action and content rather than a permission outcome.
    #[serde(default)]
    form: Option<Value>,
    /// What the state says while it waits.
    #[serde(default)]
    title: String,
    #[serde(default)]
    owner: Owner,
}

/// Whose work a permission request or question holds up.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
enum Owner {
    /// The turn: it is over once the turn is.
    #[default]
    Turn,
    /// A child session, by id, or `None` when the agent didn't name it.
    Child(Option<String>),
    /// A job whose tool call returned already.
    Job,
}

/// A child session the agent announced with `subagent_update`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ChildSession {
    /// The session that owns it: the announcement's outer session id.
    parent: String,
    /// Its Subagent item: the subagent tool call it runs for, or one of its
    /// own when no tool call was there to claim.
    item: ItemId,
    /// The item is its own, so it starts and completes with the child's
    /// work state instead of with a tool call.
    own_item: bool,
    /// The own item is completed (the child went idle).
    #[serde(default)]
    idle: bool,
    /// Every field reported so far, patched in order, plus the `prompt` and
    /// `report` taken from session-directed messages. Items carry it as
    /// `subagent` in their JSON.
    record: Value,
}

/// A subagent that runs on in the background after its tool call returned
/// (opencode 2.3: `rawOutput.metadata.status` is `running`), until its
/// child session goes quiet.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct BackgroundRun {
    /// The tool call's last `rawOutput`, completed with another status.
    raw_output: Value,
    /// The child's latest message so far: its report once it stops.
    report: String,
    /// The child's message `report` comes from.
    message: Option<ItemId>,
}

/// A session-directed message, as far as it has been reported.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct SessionMessage {
    sender: Option<String>,
    recipient: Option<String>,
    text: String,
}

/// Sans-IO ACP client for one agent process and one active session.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct AcpDriver {
    harness: Harness,
    /// Every item the harness reported, for their typed detail.
    items: ItemFeed,
    cfg: AcpConfig,
    framer: LineFramer,
    next_id: u64,
    pending: BTreeMap<String, Pending>,
    outgoing: Vec<u8>,
    phase: Phase,

    // From `initialize`.
    load_session: bool,
    /// `promptCapabilities.image`: whether `session/prompt` may carry images.
    prompt_images: bool,
    resume_session: bool,
    fork_session: bool,
    /// `sessionCapabilities.list`: whether `session/list` can name the session.
    #[serde(default)]
    list_sessions: bool,
    /// `sessionCapabilities.title`: `session/set_title` renames the session.
    #[serde(default)]
    set_title: bool,
    /// `sessionCapabilities.close`: `session/close` frees a session left behind.
    #[serde(default)]
    close_session: bool,
    /// How a prompt sent during a turn reaches it.
    #[serde(default, deserialize_with = "Steering::from_snapshot")]
    steering: Steering,
    /// `sessionCapabilities.systemPrompt` (or Antigravity's
    /// `_meta.antigravity.systemPrompt.append`): a system prompt (append
    /// mode) is accepted by the session requests.
    #[serde(default)]
    system_prompt: bool,
    /// Antigravity advertises `_meta.antigravity.systemPrompt.append`
    /// without `sessionCapabilities.systemPrompt` and expects the text
    /// under `params._meta.antigravity.systemPrompt.append` rather than
    /// top-level `params.systemPrompt`.
    #[serde(default)]
    system_prompt_in_meta: bool,
    /// `_meta.antigravity.autoReview` (agy 1.5.25): tool calls and
    /// permission requests say whether its auto review approved or
    /// escalated them.
    #[serde(default)]
    auto_review: bool,
    /// `mcpCapabilities.http`: `mcpServers` may include HTTP servers.
    #[serde(default)]
    http_mcp: bool,
    #[serde(deserialize_with = "auth_methods_compat")]
    auth_methods: Vec<AuthMethod>,
    /// Whether the launch system prompt goes in a prompt instead.
    #[serde(default)]
    injected_prompt: Injection,

    session_id: Option<String>,
    /// The agent has named the active session.
    #[serde(default)]
    titled: bool,
    /// `session/load` is replaying history; don't treat it as live activity.
    replaying: bool,
    /// The session to resume that the agent said it doesn't have.
    #[serde(default)]
    missing_session: Option<String>,
    /// The session `/new` closed while its replacement opens: requests that
    /// still went to it may come back -32002 without anything being lost.
    #[serde(default)]
    closed_session: Option<String>,
    opts: OptionState,
    harness_commands: Vec<CommandEntry>,
    commands: Vec<CommandEntry>,
    permissions: BTreeMap<String, PermissionWait>,
    /// Updates for a session whose `session/new` or `session/fork` response
    /// hasn't arrived yet, replayed once it does.
    early: Vec<(String, Value)>,
    /// Prompts sent before any session has opened, flushed in order once it
    /// does. Unlike `early`, this holds client commands, not agent traffic.
    /// Prompts sent before a session opens, or while `Command::New` /
    /// `Command::Fork` is awaiting its new session.
    queued_prompts: Vec<(String, Vec<Attachment>)>,
    /// True while a `Command::New` or `Command::Fork` RPC is awaiting its
    /// new session so prompts queue instead of hitting the old session.
    #[serde(default)]
    switching: bool,

    /// The message or thought currently streaming in chunks.
    open_item: Option<(ItemId, ItemKind)>,
    open_tools: BTreeSet<String>,
    /// Open tool calls that background work asked about. opencode reports a
    /// child's tool calls only during the prompt that launched it, so these
    /// may never finish and, outside a prompt, don't hold up
    /// [`Driver::on_quiet`].
    #[serde(default)]
    background_tools: BTreeSet<String>,
    /// Tool calls a cancelled turn left unfinished. `session/cancel` stops
    /// only the foreground turn (Copilot 1.0.106, ACP v2), so a background
    /// shell goes on and reports through `tool_call_update`s after the
    /// turn ended; those update the item but don't mean the agent works.
    detached_tools: BTreeSet<String>,
    /// Subagent tool calls that haven't been matched to a child session
    /// yet, oldest first, with the child session they run in themselves
    /// (`None` for the main conversation's).
    unclaimed_subagents: Vec<(String, Option<String>)>,
    /// Subagent tool calls that returned before a child claimed them,
    /// oldest first. Antigravity's `invoke_subagent` returns as soon as the
    /// child starts; the child's tool calls follow under the parent's
    /// session, ids prefixed `<child conversation id>:`, and claim these.
    #[serde(default)]
    returned_subagents: Vec<String>,
    /// Subagent tool calls whose kind has been reported.
    subagent_tools: BTreeSet<String>,
    /// Child session id → the subagent tool call it runs for.
    child_sessions: BTreeMap<String, String>,
    /// The message or thought streaming in each child session.
    child_open: BTreeMap<String, (ItemId, ItemKind)>,
    /// Child sessions announced with `subagent_update` (schema 1.34), by
    /// session id. Their updates carry their own session id.
    #[serde(default)]
    subagents: BTreeMap<String, ChildSession>,
    /// Session-directed messages (`session_message`) by transcript session
    /// id, then message id.
    #[serde(default)]
    session_messages: BTreeMap<String, BTreeMap<String, SessionMessage>>,
    item_seq: u64,
    /// Prompts this client sent, as items, until the session takes them:
    /// ACP agents only repeat a prompt when `session/load` replays history.
    echoes: Vec<Event>,
    echo_seq: u64,
    /// Echoed prompts whose turn hasn't ended. An agent that repeats the
    /// prompt anyway is ignored meanwhile, so it doesn't show twice.
    echoed_turns: usize,
    /// Every prompt of the session in order, from the harness's own store
    /// (see [`Driver::history_script`]), and the next one's index: each turn
    /// takes one, whether its prompt is replayed, echoed or taken from here.
    history: Vec<String>,
    history_next: usize,
    turn_open: bool,
    /// Plans the agent reported with `plan_update`, by `planId`: a
    /// `plan_removed` for any other id is ignored, as the schema asks.
    #[serde(default)]
    plans: BTreeSet<String>,
    /// Background subagent tool calls (see [`BackgroundRun`]) by item id.
    #[serde(default)]
    background_runs: BTreeMap<ItemId, BackgroundRun>,
    /// The last turn was ended by silence ([`Driver::on_quiet`]); a late
    /// reply to another client's prompt for it doesn't end it again.
    #[serde(default)]
    quiet_ended: bool,
    /// The agent sent something since the last command. Until it has, a
    /// command such as a permission answer may still be in its hands, so
    /// silence doesn't end the turn.
    #[serde(default = "yes")]
    heard: bool,

    state: Option<(RunState, Option<String>)>,
}

impl AcpDriver {
    /// A driver for one of the ACP-native harnesses.
    pub fn new(harness: Harness, cfg: AcpConfig) -> Self {
        let mut opts = OptionState {
            spawn_model: cfg.model.clone(),
            ..OptionState::default()
        };
        opts.spawn_model = cfg.model.clone();
        opts.spawn_permission = cfg.permission.as_ref().map(|p| normalize_permission(harness, p));
        opts.rebuild(harness);
        let attach = cfg.start == Start::Attach;
        let mut d = Self {
            harness,
            items: ItemFeed::new(harness),
            cfg,
            framer: LineFramer::new(MAX_LINE),
            next_id: 0,
            pending: BTreeMap::new(),
            outgoing: Vec::new(),
            phase: if attach { Phase::Ready } else { Phase::Initializing },
            load_session: false,
            prompt_images: false,
            resume_session: false,
            fork_session: false,
            list_sessions: false,
            set_title: false,
            close_session: false,
            steering: Steering::None,
            system_prompt: false,
            system_prompt_in_meta: false,
            auto_review: false,
            http_mcp: false,
            injected_prompt: Injection::No,
            auth_methods: Vec::new(),
            session_id: None,
            titled: false,
            replaying: false,
            missing_session: None,
            closed_session: None,
            opts,
            harness_commands: Vec::new(),
            commands: Vec::new(),
            permissions: BTreeMap::new(),
            early: Vec::new(),
            queued_prompts: Vec::new(),
            switching: false,
            open_item: None,
            open_tools: BTreeSet::new(),
            background_tools: BTreeSet::new(),
            detached_tools: BTreeSet::new(),
            unclaimed_subagents: Vec::new(),
            returned_subagents: Vec::new(),
            subagent_tools: BTreeSet::new(),
            child_sessions: BTreeMap::new(),
            child_open: BTreeMap::new(),
            subagents: BTreeMap::new(),
            session_messages: BTreeMap::new(),
            item_seq: 0,
            echoes: Vec::new(),
            echo_seq: 0,
            echoed_turns: 0,
            history: Vec::new(),
            history_next: 0,
            turn_open: false,
            plans: BTreeSet::new(),
            background_runs: BTreeMap::new(),
            quiet_ended: false,
            heard: true,
            state: None,
        };
        d.rebuild_commands();
        d
    }

    /// The agent's id for the active session, once known.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Every config option the agent reports, including ones with no
    /// [`OptionId`] (Copilot's custom agent, opencode variants, ...).
    pub fn config_options(&self) -> &[ConfigOption] {
        &self.opts.config
    }

    /// The agent's authentication methods, from `initialize`.
    pub fn auth_methods(&self) -> &[AuthMethod] {
        &self.auth_methods
    }

    /// Sets any config option by its ACP id (see [`Self::config_options`]).
    pub fn set_config(&mut self, config_id: &str, value: &str) -> Result<Vec<u8>, DriverError> {
        let sid = self.require_session()?;
        let boolean = self
            .opts
            .config
            .iter()
            .any(|o| o.id == config_id && matches!(o.value, ConfigValue::Boolean { .. }));
        let params = set_config_params(&sid, config_id, value, boolean);
        Ok(self.request("session/set_config_option", params, Pending::SetConfig))
    }

    /// Runs one of the agent's [`Self::auth_methods`], then opens the session.
    /// Some methods (Cursor `cursor_login`, Grok Build `grok.com`) open a browser on the host, so
    /// this is only sent when the user asks for it.
    pub fn authenticate(&mut self, method_id: &str) -> Vec<u8> {
        self.request(
            "authenticate",
            json!({ "methodId": method_id }),
            Pending::Authenticate,
        )
    }

    fn require_session(&self) -> Result<String, DriverError> {
        self.session_id.clone().ok_or(DriverError::NotStarted)
    }

    fn unsupported(&self, what: &'static str) -> DriverError {
        DriverError::Unsupported {
            harness: self.harness,
            what,
        }
    }

    // ---- Outgoing -------------------------------------------------------

    /// The id of a `session/prompt` ends in [`PROMPT_ID_SUFFIX`].
    fn request(&mut self, method: &str, params: Value, kind: Pending) -> Vec<u8> {
        let suffix = if kind == Pending::Prompt {
            PROMPT_ID_SUFFIX
        } else {
            ""
        };
        let id = format!("{}-{}{suffix}", self.cfg.client_tag, self.next_id);
        self.next_id += 1;
        self.pending.insert(id.clone(), kind);
        line(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
    }

    fn notification(method: &str, params: Value) -> Vec<u8> {
        line(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    /// Params of a `session/new`, `session/load`, `session/resume` or
    /// `session/fork`: the launch system prompt rides along in `append`
    /// mode, unless it goes in the first prompt instead.
    ///
    /// Antigravity 1.5.26+ loads the session MCP servers' tools lazily
    /// (`call_mcp_tool`) unless asked for eager loading in `_meta`. ACC
    /// doesn't ask: the lazy call names its server and tool apart, while an
    /// eager one is `mcp_<server>_<tool>`, ambiguous once a name has an `_`.
    fn session_params(&self, session_id: Option<&str>) -> Value {
        let mut p = json!({ "cwd": self.cfg.cwd, "mcpServers": self.mcp_servers() });
        if let Some(id) = session_id {
            p["sessionId"] = json!(id);
        }
        let text = crate::progress::with_ask_for_plan(
            self.cfg.system_prompt.as_deref(),
            self.cfg.ask_for_plan && self.system_prompt,
        )
        .filter(|_| self.injected_prompt == Injection::No);
        if let Some(text) = &text {
            if self.system_prompt_in_meta {
                p["_meta"] = json!({
                    "antigravity": {
                        "systemPrompt": { "append": text },
                    },
                });
            } else {
                p["systemPrompt"] = json!({
                    "mode": "append",
                    "content": [{ "type": "text", "text": text }],
                });
            }
        }
        p
    }

    /// `mcpServers` for a session that opens.
    fn mcp_servers(&self) -> Vec<Value> {
        self.cfg.mcp_servers.iter().map(SessionMcpServer::acp).collect()
    }

    /// Refuses to open a session when it has HTTP MCP servers the agent
    /// didn't advertise `mcpCapabilities.http` for, rather than dropping them.
    fn check_http_mcp(&self) -> Result<(), DriverError> {
        if !self.http_mcp && self.cfg.mcp_servers.iter().any(SessionMcpServer::is_http) {
            return Err(self.unsupported(
                "session MCP servers over HTTP (the agent did not advertise mcpCapabilities.http; give it a stdio server)",
            ));
        }
        Ok(())
    }

    fn open_session(&mut self) -> Vec<u8> {
        match self.cfg.start.clone() {
            Start::New | Start::Attach => {
                let params = self.session_params(None);
                self.request("session/new", params, Pending::NewSession)
            }
            Start::Resume { session_id } => {
                let params = self.session_params(Some(&session_id));
                if self.load_session {
                    self.replaying = true;
                    self.request("session/load", params, Pending::Load { session_id })
                } else if self.resume_session {
                    self.request("session/resume", params, Pending::Resume { session_id })
                } else {
                    Vec::new()
                }
            }
        }
    }

    /// `session/prompt` with text and image blocks. An image-only prompt
    /// carries no text block.
    fn prompt(&mut self, text: &str, attachments: &[Attachment]) -> Result<Vec<u8>, DriverError> {
        let sid = self.require_session()?;
        let prompt = match self.cfg.system_prompt.as_deref() {
            // A slash command must stay first to be one; the system prompt
            // waits for the next prompt.
            Some(system) if self.injected_prompt == Injection::Due && !text.trim_start().starts_with('/') => {
                self.injected_prompt = Injection::Yes;
                prompt_blocks(&inject_system_prompt(system, text), attachments)
            }
            _ => prompt_blocks(text, attachments),
        };
        let bytes = self.request(
            "session/prompt",
            json!({ "sessionId": sid, "prompt": prompt }),
            Pending::Prompt,
        );
        Ok(bytes)
    }

    /// Checks image support and sends, for a prompt whose session is ready
    /// (either immediately, or flushed from [`Self::queued_prompts`]).
    fn try_prompt(&mut self, text: String, attachments: Vec<Attachment>) -> Result<Vec<u8>, DriverError> {
        if !attachments.is_empty() && !self.prompt_images {
            return Err(DriverError::Unsupported {
                harness: self.harness,
                what: "images (the agent did not advertise promptCapabilities.image)",
            });
        }
        let shown = if text.is_empty() { "[image]" } else { &text }.to_owned();
        if self.steering == Steering::Request
            && self.turn_running()
            && let Ok(sid) = self.require_session()
        {
            let prompt = prompt_blocks(&text, &attachments);
            let refs = attachment_refs(&attachments);
            let bytes = self.request(
                "_session/steering",
                json!({ "sessionId": sid, "prompt": prompt }),
                Pending::Steer { text, attachments },
            );
            self.echo_steer(&shown, refs);
            return Ok(bytes);
        }
        if self.steering == Steering::Prompt && self.turn_running() && self.require_session().is_ok() {
            // The running turn takes this prompt, and the agent answers the
            // earlier one at once: only this one's reply ends the turn.
            for p in self.pending.values_mut() {
                if *p == Pending::Prompt {
                    *p = Pending::Superseded;
                }
            }
            let bytes = self.prompt(&text, &attachments)?;
            self.echo_steer(&shown, attachment_refs(&attachments));
            return Ok(bytes);
        }
        let bytes = self.prompt(&text, &attachments)?;
        self.echo_prompt(&shown, &attachments);
        Ok(bytes)
    }

    /// Flushes prompts queued while a session was opening or switching.
    fn flush_queued_prompts(&mut self) {
        if self.switching || self.session_id.is_none() {
            return;
        }
        for (text, attachments) in std::mem::take(&mut self.queued_prompts) {
            if let Ok(bytes) = self.try_prompt(text, attachments) {
                self.outgoing.extend(bytes);
            }
        }
    }

    /// Whether a `session/prompt` is awaiting its response.
    fn turn_running(&self) -> bool {
        self.pending.values().any(|p| matches!(p, Pending::Prompt))
    }

    /// Shows a steering prompt. It belongs to the turn already running, so
    /// unlike [`Self::echo_prompt`] it doesn't open another turn.
    fn echo_steer(&mut self, text: &str, images: Value) {
        self.echo_seq += 1;
        self.history_next += 1;
        push_prompt(
            &mut self.items,
            format!("prompt-{}", self.echo_seq),
            text,
            images,
            &mut self.echoes,
        );
    }

    fn echo_prompt(&mut self, text: &str, attachments: &[Attachment]) {
        self.echo_seq += 1;
        self.echoed_turns += 1;
        self.history_next += 1;
        self.turn_open = true;
        self.quiet_ended = false;
        push_prompt(
            &mut self.items,
            format!("prompt-{}", self.echo_seq),
            text,
            attachment_refs(attachments),
            &mut self.echoes,
        );
    }

    /// A turn whose prompt nobody showed began: show it from the history.
    fn open_turn(&mut self, out: &mut Vec<Event>) {
        if self.turn_open {
            return;
        }
        self.turn_open = true;
        self.quiet_ended = false;
        let n = self.history_next;
        self.history_next += 1;
        if let Some(text) = self.history.get(n).cloned() {
            push_prompt(&mut self.items, format!("history-{n}"), &text, Value::Null, out);
        }
    }

    /// Sends `/name args` if the agent advertises one of `names`, or if the
    /// harness is known to handle the first name without advertising it.
    fn slash(&mut self, names: &[&str], args: &str, what: &'static str) -> Result<Vec<u8>, DriverError> {
        let advertised = names.iter().find(|n| {
            self.harness_commands.iter().any(|c| c.name == **n)
                || self
                    .commands
                    .iter()
                    .any(|c| c.name == **n && c.exec == Exec::Text)
        });
        // opencode 1.18.35 runs `/compact` over ACP without listing it.
        let known = names
            .first()
            .filter(|_| self.harness == Harness::Opencode && what == "compact");
        let name = advertised.or(known).ok_or_else(|| self.unsupported(what))?;
        let text = if args.is_empty() {
            format!("/{name}")
        } else {
            format!("/{name} {args}")
        };
        self.prompt(&text, &[])
    }

    fn answer_permission(&mut self, rpc_id: Value, outcome: Value) {
        self.outgoing.extend(line(
            &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "outcome": outcome } }),
        ));
    }

    /// Answers a form elicitation: `accept` with `content`, `decline` or `cancel`.
    fn answer_form(&mut self, rpc_id: Value, action: &str, content: Option<Value>) {
        let mut result = json!({ "action": action });
        if let Some(c) = content {
            result["content"] = c;
        }
        self.outgoing
            .extend(line(&json!({ "jsonrpc": "2.0", "id": rpc_id, "result": result })));
    }

    // ---- Incoming -------------------------------------------------------

    fn handle_line(&mut self, text: &str, out: &mut Vec<Event>) {
        let Ok(msg) = serde_json::from_str::<Value>(text) else {
            out.push(Event::Unrecognized { raw: text.to_owned() });
            return;
        };
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").filter(|v| !v.is_null());
        match (method, id) {
            (Some(m), Some(id)) => self.on_agent_request(m, id.clone(), &msg, out),
            (Some(m), None) => self.on_notification(m, &msg, out),
            (None, Some(id)) if msg.get("result").is_some() || msg.get("error").is_some() => {
                self.on_response(id, &msg, out);
            }
            _ => out.push(Event::Unrecognized { raw: text.to_owned() }),
        }
    }

    fn on_response(&mut self, id: &Value, msg: &Value, out: &mut Vec<Event>) {
        let key = id_key(id);
        let result = msg.get("result");
        let error = msg.get("error");
        let Some(kind) = self.pending.remove(&key) else {
            // Another client's request (shared agent, or an earlier connection
            // in a replayed log). Learn what we can from the shape.
            if let Some(r) = result {
                self.observe_foreign_result(r, out);
            }
            return;
        };
        if let Some(err) = error {
            self.on_error(kind, err, out);
            return;
        }
        let r = result.cloned().unwrap_or(Value::Null);
        match kind {
            Pending::Initialize => self.on_initialized(&r, out),
            // Logging in again on an open session changes nothing else.
            Pending::Authenticate if self.phase != Phase::NeedsAuth => {}
            Pending::Authenticate => {
                self.phase = Phase::Opening;
                let bytes = self.open_session();
                self.outgoing.extend(bytes);
            }
            Pending::NewSession | Pending::Fork => {
                let sid = r.get("sessionId").and_then(Value::as_str).map(str::to_owned);
                if let Some(sid) = sid {
                    // A fork has the history that carried it already.
                    if self.injected_prompt != Injection::No {
                        self.injected_prompt = if matches!(kind, Pending::NewSession) {
                            Injection::Due
                        } else {
                            Injection::Yes
                        };
                    }
                    self.on_session_open(sid, &r, out);
                } else {
                    self.fail("agent returned no sessionId", out);
                }
            }
            Pending::Load { session_id } | Pending::Resume { session_id } => {
                self.on_session_open(session_id, &r, out);
            }
            Pending::Prompt => {
                self.echoed_turns = self.echoed_turns.saturating_sub(1);
                self.on_turn_end(&r, out);
                self.ask_title();
            }
            // The turn goes on under the prompt that steered it. A reply that
            // ended a turn before the steer arrived still counts its usage.
            Pending::Superseded => push_usage(&r, out),
            Pending::Steer { text, attachments } => {
                // The turn ended before the agent could take the steer: it
                // was shown as part of that turn, so send it as the next
                // without showing it again.
                if r.get("outcome").and_then(Value::as_str) == Some("promptRequired") {
                    let bytes = if self.turn_running() {
                        // Another prompt began a turn meanwhile: steer that one.
                        self.require_session().map(|sid| {
                            self.request(
                                "_session/steering",
                                json!({ "sessionId": sid, "prompt": prompt_blocks(&text, &attachments) }),
                                Pending::Steer { text, attachments },
                            )
                        })
                    } else {
                        self.prompt(&text, &attachments).inspect(|_| {
                            // What `echo_prompt` does, less the echo.
                            self.echoed_turns += 1;
                            self.turn_open = true;
                        })
                    };
                    if let Ok(bytes) = bytes {
                        self.outgoing.extend(bytes);
                    }
                }
            }
            Pending::ListSessions => self.listed_sessions(&r, out),
            Pending::SetConfig => {
                if r.get("configOptions").is_some() {
                    self.opts.absorb_response(&r);
                    self.options_changed(out);
                }
            }
            Pending::SetMode { mode } => {
                self.opts.set_current_mode(&mode);
                self.options_changed(out);
            }
            Pending::SetModel { model } => {
                self.opts.set_current_model(&model);
                self.options_changed(out);
            }
            Pending::SetTitle { title } => {
                self.titled = true;
                out.push(Event::TitleChanged { title });
            }
            Pending::Close => {}
        }
    }

    fn on_error(&mut self, kind: Pending, err: &Value, out: &mut Vec<Event>) {
        let code = err.get("code").and_then(Value::as_i64);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("error")
            .to_owned();
        let message = if code == Some(QUOTA_EXCEEDED) {
            with_provider_detail(quota_reached(message), err.get("data"))
        } else if matches!(kind, Pending::Prompt) {
            with_provider_detail(message, err.get("data"))
        } else {
            message
        };
        match kind {
            Pending::NewSession | Pending::Load { .. } | Pending::Resume { .. }
                if code == Some(AUTH_REQUIRED) =>
            {
                self.replaying = false;
                self.phase = Phase::NeedsAuth;
                let methods = self
                    .auth_methods
                    .iter()
                    .map(|m| m.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let msg = if methods.is_empty() {
                    message.clone()
                } else {
                    format!("{message} (methods: {methods})")
                };
                self.set_state(
                    RunState::Blocked {
                        kind: BlockKind::Auth,
                    },
                    Some(msg),
                    out,
                );
                out.push(Event::AuthRequired {
                    message,
                    methods: self.auth_methods.clone(),
                });
            }
            Pending::Load { session_id } | Pending::Resume { session_id }
                if code == Some(RESOURCE_NOT_FOUND) =>
            {
                self.replaying = false;
                self.session_gone(session_id, out);
            }
            // The open session went away under us (Antigravity 1.5.23
            // checks the session first and answers -32002; before, it said
            // -32602 as if the prompt or the option were wrong).
            Pending::Prompt | Pending::SetConfig | Pending::SetMode { .. } | Pending::SetModel { .. }
                if code == Some(RESOURCE_NOT_FOUND)
                    && self.session_id.is_some()
                    && self.closed_session != self.session_id =>
            {
                if matches!(kind, Pending::Prompt) {
                    self.echoed_turns = self.echoed_turns.saturating_sub(1);
                    self.turn_open = false;
                    self.close_turn_items(out);
                }
                let sid = self.session_id.clone().unwrap_or_default();
                self.session_gone(sid, out);
                if matches!(kind, Pending::Prompt) {
                    out.push(Event::TurnCompleted);
                }
            }
            // A failed or cancelled login leaves the session waiting for
            // another try.
            Pending::Authenticate if self.phase == Phase::NeedsAuth => {
                let message = format!("authentication failed: {message}");
                self.set_state(
                    RunState::Blocked {
                        kind: BlockKind::Auth,
                    },
                    Some(message.clone()),
                    out,
                );
                out.push(Event::AuthRequired {
                    message,
                    methods: self.auth_methods.clone(),
                });
            }
            Pending::Authenticate => out.push(Event::Notice {
                message: format!("authentication failed: {message}"),
            }),
            Pending::Initialize | Pending::NewSession | Pending::Load { .. } | Pending::Resume { .. } => {
                self.replaying = false;
                self.switching = false;
                self.fail(&message, out);
            }
            Pending::Prompt => {
                self.echoed_turns = self.echoed_turns.saturating_sub(1);
                self.turn_open = false;
                self.close_turn_items(out);
                self.set_state(RunState::Error, Some(message), out);
                out.push(Event::TurnCompleted);
            }
            // A rejected fork, setting or name leaves the session as it was.
            Pending::Fork
            | Pending::Steer { .. }
            | Pending::SetConfig
            | Pending::SetMode { .. }
            | Pending::SetModel { .. }
            | Pending::SetTitle { .. } => {
                let what = match kind {
                    Pending::Fork => "fork the session",
                    Pending::Steer { .. } => "steer the turn",
                    Pending::SetMode { .. } => "change the mode",
                    Pending::SetModel { .. } => "change the model",
                    Pending::SetTitle { .. } => "rename the session",
                    _ => "change the setting",
                };
                out.push(Event::Notice {
                    message: format!("Couldn't {what}: {message}"),
                });
                if matches!(kind, Pending::Fork) {
                    self.switching = false;
                    self.flush_queued_prompts();
                }
            }
            // The session keeps the name it has; a session that wouldn't
            // close is the agent's to keep. A steered prompt's turn ends with
            // the prompt that steered it.
            Pending::ListSessions | Pending::Close | Pending::Superseded => {}
        }
    }

    /// The agent says it has no session `session_id`: report
    /// [`DriverError::SessionNotFound`] (through [`Driver::failure`] too),
    /// since nothing more can happen on it.
    fn session_gone(&mut self, session_id: String, out: &mut Vec<Event>) {
        self.drop_requests(out);
        let err = DriverError::SessionNotFound(session_id.clone());
        self.missing_session = Some(session_id);
        self.fail(&err.to_string(), out);
    }

    fn fail(&mut self, message: &str, out: &mut Vec<Event>) {
        self.phase = Phase::Failed;
        self.queued_prompts.clear();
        self.set_state(RunState::Error, Some(message.to_owned()), out);
    }

    fn on_initialized(&mut self, r: &Value, out: &mut Vec<Event>) {
        let version = r.get("protocolVersion").and_then(Value::as_u64);
        if version != Some(PROTOCOL_VERSION) {
            let v = version.map_or_else(|| "none".to_owned(), |v| v.to_string());
            self.fail(
                &format!("agent speaks ACP version {v}, ACC speaks {PROTOCOL_VERSION}"),
                out,
            );
            return;
        }
        self.absorb_capabilities(r);
        if matches!(self.cfg.start, Start::Resume { .. }) && !self.load_session && !self.resume_session {
            self.fail("agent can't load or resume sessions", out);
            return;
        }
        if self.cfg.system_prompt.is_some() && self.cfg.start != Start::Attach && !self.system_prompt {
            // Cursor, Copilot and opencode take no `systemPrompt`.
            self.injected_prompt = Injection::Yes;
            out.push(Event::Notice {
                message:
                    "The agent takes no system prompt, so it goes ahead of each new session's first prompt"
                        .into(),
            });
        }
        if let Err(e) = self.check_http_mcp() {
            self.fail(&e.to_string(), out);
            return;
        }
        if self.cfg.ask_for_plan && self.cfg.start != Start::Attach && !self.system_prompt {
            out.push(Event::Notice {
                message: "The agent can't take a system prompt, so it isn't asked to keep a to-do list"
                    .into(),
            });
        }
        self.phase = Phase::Opening;
        let bytes = self.open_session();
        self.outgoing.extend(bytes);
    }

    fn absorb_capabilities(&mut self, r: &Value) {
        let caps = r.get("agentCapabilities").unwrap_or(&Value::Null);
        let session_caps = caps.get("sessionCapabilities").unwrap_or(&Value::Null);
        let has = |k: &str| session_caps.get(k).is_some_and(|v| !v.is_null());
        self.load_session = caps.get("loadSession").and_then(Value::as_bool).unwrap_or(false);
        self.prompt_images = caps
            .pointer("/promptCapabilities/image")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.resume_session = has("resume");
        self.fork_session = has("fork");
        self.list_sessions = has("list");
        self.set_title = has("title");
        self.close_session = has("close");
        // opencode 2.2.7 and Copilot 1.0.125 advertise it beside `agentCapabilities`.
        let advertised = [r.get("_meta"), caps.get("_meta")]
            .into_iter()
            .flatten()
            .any(|m| m.pointer("/steering/supported").and_then(Value::as_bool) == Some(true));
        // Antigravity 1.5.31 steers with `session/prompt` and says nothing.
        let agy_steers = self.harness == Harness::Antigravity
            && r.pointer("/agentInfo/version")
                .and_then(Value::as_str)
                .is_some_and(|v| crate::harness::version_at_least(v, "1.5.31"));
        self.steering = if advertised {
            Steering::Request
        } else if agy_steers {
            Steering::Prompt
        } else {
            Steering::None
        };
        let standard_system_prompt = has("systemPrompt");
        let agy_system_prompt = caps
            .pointer("/_meta/antigravity/systemPrompt/append")
            .and_then(Value::as_bool)
            == Some(true);
        self.system_prompt = standard_system_prompt || agy_system_prompt;
        self.system_prompt_in_meta = !standard_system_prompt && agy_system_prompt;
        self.http_mcp = caps
            .pointer("/mcpCapabilities/http")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.auto_review = caps
            .pointer("/_meta/antigravity/autoReview")
            .and_then(Value::as_bool)
            == Some(true);
        self.auth_methods = r
            .get("authMethods")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(auth_method)
            .collect();
        self.rebuild_commands();
    }

    fn on_session_open(&mut self, session_id: String, r: &Value, out: &mut Vec<Event>) {
        if self.session_id.as_ref().is_some_and(|old| *old != session_id) {
            self.drop_requests(out);
            self.reset_session();
        }
        self.replaying = false;
        self.switching = false;
        self.turn_open = false;
        self.closed_session = None;
        self.phase = Phase::Ready;
        self.close_open_item(out);
        self.opts.absorb_response(r);
        self.opts.rebuild(self.harness);
        self.session_id = Some(session_id.clone());
        let bytes = self.apply_startup_model();
        self.outgoing.extend(bytes);
        let bytes = self.apply_startup_permission();
        self.outgoing.extend(bytes);
        out.push(Event::SessionStarted {
            harness: self.harness,
            native_id: session_id,
            model: self.opts.current_model(),
        });
        out.push(Event::OptionsChanged);
        self.refresh_palette(out);
        // A prompt the agent asked while `session/load` replayed (Antigravity
        // 1.5.15 asks a running session's open prompts again) still waits.
        self.rest(RunState::Idle, None, out);
        // In order, so a child's announcement precedes its own updates.
        for (sid, msg) in std::mem::take(&mut self.early) {
            if self.session_id.as_deref() == Some(sid.as_str()) || self.subagents.contains_key(&sid) {
                self.on_notification("session/update", &msg, out);
            }
        }
        self.flush_queued_prompts();
    }

    fn reset_session(&mut self) {
        self.titled = false;
        self.permissions.clear();
        self.open_item = None;
        self.open_tools.clear();
        self.background_tools.clear();
        self.detached_tools.clear();
        self.unclaimed_subagents.clear();
        self.returned_subagents.clear();
        self.subagent_tools.clear();
        self.child_sessions.clear();
        self.child_open.clear();
        self.subagents.clear();
        self.session_messages.clear();
        self.background_runs.clear();
        self.harness_commands.clear();
        self.rebuild_commands();
        self.history.clear();
        self.history_next = 0;
        self.plans.clear();
    }

    /// Completes whatever the turn left open. A cancelled or failed turn can
    /// leave tool calls without a final status. Requests from background
    /// work stay open, and so do the tool calls they are about.
    fn close_turn_items(&mut self, out: &mut Vec<Event>) {
        self.close_open_item(out);
        // agy keeps the prompt open while a subagent works (1.5.15).
        self.returned_subagents.clear();
        for (_, (id, _)) in std::mem::take(&mut self.child_open) {
            self.items.complete(id, Value::Null, out);
        }
        let over = self.take_turn_requests();
        self.background_tools = self
            .permissions
            .values()
            .filter_map(|w| w.tool_call_id.clone())
            .filter(|id| self.open_tools.contains(id))
            .collect();
        let kept = self.background_tools.clone();
        for id in std::mem::replace(&mut self.open_tools, kept) {
            if !self.open_tools.contains(&id) {
                self.items.complete(id, Value::Null, out);
            }
        }
        for request_id in over.into_keys() {
            out.push(Event::PermissionResolved { request_id });
        }
    }

    /// Takes the open requests that end with the turn, leaving those from
    /// work that goes on without it.
    fn take_turn_requests(&mut self) -> BTreeMap<String, PermissionWait> {
        let (kept, over) = std::mem::take(&mut self.permissions)
            .into_iter()
            .partition(|(_, w)| self.in_background(w));
        self.permissions = kept;
        over
    }

    /// The session is gone or replaced: nobody waits for an answer anymore.
    fn drop_requests(&mut self, out: &mut Vec<Event>) {
        for request_id in std::mem::take(&mut self.permissions).into_keys() {
            out.push(Event::PermissionResolved { request_id });
        }
    }

    /// Whether a request comes from work that outlives the turn: a
    /// background subagent, or a job whose tool call returned. Antigravity
    /// keeps the prompt open while such work runs, and cancelling the
    /// prompt stops it, so its requests are always the turn's.
    fn in_background(&self, wait: &PermissionWait) -> bool {
        if self.harness == Harness::Antigravity {
            return false;
        }
        match &wait.owner {
            Owner::Turn => false,
            Owner::Job | Owner::Child(None) => true,
            Owner::Child(Some(child)) => self.child_outlives_turn(child),
        }
    }

    /// Whether child session `child` runs on when the turn ends: it, or a
    /// child session it runs under, isn't held by a subagent call the main
    /// conversation still waits on.
    fn child_outlives_turn(&self, child: &str) -> bool {
        let mut child = child;
        let mut seen = BTreeSet::new();
        while seen.insert(child) {
            let announced = self.subagents.get(child);
            let Some(item) = announced
                .map(|c| &c.item)
                .or_else(|| self.child_sessions.get(child))
            else {
                return true;
            };
            if self.background_runs.contains_key(item) {
                return true;
            }
            let above = match announced {
                Some(c) => Some(c.parent.as_str()).filter(|p| self.subagents.contains_key(*p)),
                None => self.opencode_child(item),
            };
            match above {
                Some(parent) => child = parent,
                None => return !self.open_tools.contains(item),
            }
        }
        true
    }

    /// The child session in the id opencode gives a child's tool call,
    /// `<child session>:<call id>`.
    fn opencode_child<'a>(&self, tool_call_id: &'a str) -> Option<&'a str> {
        let (child, _) = tool_call_id.split_once(':')?;
        (self.harness == Harness::Opencode && child.starts_with("ses_")).then_some(child)
    }

    /// Sets `state`, unless a request is open: then the session stays
    /// blocked on it.
    fn rest(&mut self, state: RunState, message: Option<String>, out: &mut Vec<Event>) {
        let blocked = |w: &PermissionWait| {
            let kind = if w.form.is_some() {
                BlockKind::Question
            } else {
                BlockKind::Permission
            };
            (RunState::Blocked { kind }, Some(w.title.clone()))
        };
        // The one the state already names, if it is still open.
        let open = self
            .permissions
            .values()
            .map(blocked)
            .find(|b| self.state.as_ref() == Some(b))
            .or_else(|| self.permissions.values().next().map(blocked));
        let (state, message) = open.unwrap_or((state, message));
        self.set_state(state, message, out);
    }

    /// A background request was answered or withdrawn. Outside a turn
    /// nothing else may be reported until the work is done, so the state
    /// moves on now.
    fn unblock(&mut self, out: &mut Vec<Event>) {
        if !self.turn_open && matches!(self.state, Some((RunState::Blocked { .. }, _))) {
            self.rest(self.between_turns(), None, out);
        }
    }

    /// The state outside a turn, with nothing to answer.
    fn between_turns(&self) -> RunState {
        if self.background_runs.is_empty() {
            RunState::Idle
        } else {
            RunState::Waiting
        }
    }

    fn on_turn_end(&mut self, r: &Value, out: &mut Vec<Event>) {
        self.turn_open = false;
        if r.get("stopReason").and_then(Value::as_str) == Some("cancelled") {
            self.detached_tools.extend(self.open_tools.iter().cloned());
        }
        self.close_turn_items(out);
        push_usage(r, out);
        let stop = r.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn");
        let (state, message) = match stop {
            // A background subagent reports back by waking the agent.
            "end_turn" if !self.background_runs.is_empty() => (RunState::Waiting, None),
            "end_turn" => (RunState::Done, None),
            "cancelled" => (RunState::Idle, None),
            // The turn failed after the prompt was taken (schema 1.25),
            // with the failure as a JSON-RPC error.
            "error" => (
                RunState::Error,
                Some(
                    r.pointer("/error/message")
                        .and_then(Value::as_str)
                        .map_or_else(|| "error".to_owned(), |m| one_line(m, 200)),
                ),
            ),
            other => (RunState::Done, Some(other.to_owned())),
        };
        if state == RunState::Error {
            self.set_state(state, message, out);
        } else {
            self.rest(state, message, out);
        }
        out.push(Event::TurnCompleted);
    }

    /// Asks `session/list` for the session's name after a turn, for agents
    /// that name sessions without saying so (opencode titles it from the
    /// first prompt while the turn runs). The reply lands in the shared log,
    /// so attached clients learn the name too.
    fn ask_title(&mut self) {
        if !self.list_sessions || self.titled || self.session_id.is_none() {
            return;
        }
        let params = json!({ "cwd": self.cfg.cwd });
        let bytes = self.request("session/list", params, Pending::ListSessions);
        self.outgoing.extend(bytes);
    }

    /// Adopts the active session's name from a `session/list` result.
    fn listed_sessions(&mut self, r: &Value, out: &mut Vec<Event>) {
        let Some(sid) = self.session_id.as_deref() else {
            return;
        };
        let title = r
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|s| s.get("sessionId").and_then(Value::as_str) == Some(sid))
            .and_then(|s| title_at(s, "title"))
            .filter(|t| !t.starts_with(PLACEHOLDER_TITLE));
        if let Some(title) = title {
            self.titled = true;
            out.push(Event::TitleChanged { title });
        }
    }

    /// A response to a request this client didn't send.
    fn observe_foreign_result(&mut self, r: &Value, out: &mut Vec<Event>) {
        if r.get("agentCapabilities").is_some() {
            self.absorb_capabilities(r);
        } else if r.get("stopReason").is_some() {
            if std::mem::take(&mut self.quiet_ended) && !self.turn_open {
                // Silence already ended this turn.
                return;
            }
            self.on_turn_end(r, out);
        } else if r.get("sessions").is_some() {
            self.listed_sessions(r, out);
        } else if let Some(sid) = r.get("sessionId").and_then(Value::as_str) {
            // Another client opened or forked a session; follow it.
            self.on_session_open(sid.to_owned(), r, out);
        } else if r.get("configOptions").is_some() || r.get("modes").is_some() {
            // Also how another client's `session/load` ends, after the
            // history it replayed.
            self.turn_open = false;
            self.opts.absorb_response(r);
            self.options_changed(out);
        }
    }

    fn on_agent_request(&mut self, method: &str, id: Value, msg: &Value, out: &mut Vec<Event>) {
        let params = msg.get("params").unwrap_or(&Value::Null);
        match method {
            "session/request_permission" => return self.on_permission(id, params, out),
            "elicitation/create" if str_at(params, "mode").is_none_or(|m| m == "form") => {
                return self.on_form(id, params, out);
            }
            // Only forms were advertised.
            "elicitation/create" => return self.answer_form(id, "decline", None),
            _ => {}
        }
        // ACC advertises no fs or terminal capability. Answer anything else
        // (including extensions like `cursor/ask_question`) so the agent
        // never waits on a request nobody will serve.
        self.outgoing.extend(line(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": METHOD_NOT_FOUND, "message": format!("{method} is not supported by ACC") },
        })));
        out.push(Event::Native {
            kind: method.to_owned(),
            payload: params.clone(),
        });
    }

    fn on_permission(&mut self, id: Value, params: &Value, out: &mut Vec<Event>) {
        // An empty `rawInput` says nothing: Cursor starts tool calls while
        // the model is still writing their input.
        let tool = &without_empty_input(params.get("toolCall").unwrap_or(&Value::Null));
        // A child session's request names the child's own tool call.
        let sid = str_at(params, "sessionId");
        let scoped = tool
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(|t| self.scoped_tool(sid, t));
        let tool_call_id = scoped.as_ref().map(|(id, _)| id.clone());
        let tagged = tool.pointer("/_meta/opencode~1child-session");
        let owner = self.request_owner(sid, tagged, tool_call_id.as_deref());
        // agy puts its review on the request; the tool call may carry it too.
        let approval = self.approval_of(params).or_else(|| self.approval_of(tool));
        if let Some((tid, child)) = scoped {
            let child = child.or_else(|| {
                let id = str_at(tagged?, "id")?;
                let item = self.subagent_for(id, str_at(tagged?, "parentID"))?;
                Some((id.to_owned(), item))
            });
            let before = self.reviewed(&tid);
            if self.open_tools.contains(&tid) {
                self.upgrade_to_subagent(&tid, tool, child.map(|(c, _)| c), out);
            } else if !matches!(owner, Owner::Job) {
                self.start_tool(tid.clone(), tool, child, out);
            }
            self.note_approval(&tid, before, approval.clone(), out);
        }
        let options: Vec<PermissionOption> = params
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|o| {
                let id = o.get("optionId")?.as_str()?.to_owned();
                let label = o.get("name").and_then(Value::as_str).unwrap_or(&id).to_owned();
                let kind = match o.get("kind").and_then(Value::as_str) {
                    Some("allow_once") => Some(PermissionOptionKind::AllowOnce),
                    Some("allow_always") => Some(PermissionOptionKind::AllowAlways),
                    Some("reject_once") => Some(PermissionOptionKind::RejectOnce),
                    Some("reject_always") => Some(PermissionOptionKind::RejectAlways),
                    _ => None,
                };
                Some(PermissionOption { id, label, kind })
            })
            .collect();
        if self.harness == Harness::Opencode
            && crate::harness::opencode_auto(self.cfg.permission.as_deref())
            && let Some(opt) = options
                .iter()
                .find(|o| o.kind == Some(PermissionOptionKind::AllowOnce))
                .or_else(|| {
                    options
                        .iter()
                        .find(|o| o.kind == Some(PermissionOptionKind::AllowAlways))
                })
        {
            self.answer_permission(id, json!({ "outcome": "selected", "optionId": opt.id }));
            if let Some(tid) = tool_call_id {
                out.push(Event::ItemApproval {
                    id: tid,
                    approval: Approval {
                        approved_by: ApprovedBy::Policy,
                        trigger: None,
                        mode: Some("auto".into()),
                    },
                });
            }
            return;
        }
        let title = tool
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Permission requested")
            .to_owned();
        let request_id = id_key(&id);
        let wait = PermissionWait {
            rpc_id: id,
            tool_call_id,
            option_ids: options.iter().map(|o| o.id.clone()).collect(),
            form: None,
            title: title.clone(),
            owner,
        };
        if let Some(tid) = wait.tool_call_id.clone().filter(|_| self.in_background(&wait)) {
            self.background_tools.insert(tid);
        }
        self.settle_queued(out);
        self.permissions.insert(request_id.clone(), wait);
        let native = tool
            .get("rawInput")
            .or_else(|| {
                let tid = self.permissions.get(&request_id)?.tool_call_id.as_deref()?;
                self.items.native(tid)?.get("rawInput")
            })
            .cloned()
            .unwrap_or(Value::Null);
        let item_id = self
            .permissions
            .get(&request_id)
            .and_then(|w| w.tool_call_id.clone());
        // The tool call was started above when it wasn't open, so its kind is known.
        let detail = Some(self.items.preview(item_id.as_deref(), ItemKind::ToolCall, tool));
        // Copilot 1.0.127+ asks about read-only shell commands in manual mode
        // and marks them so.
        let read_only = params
            .pointer("/_meta/github.com~1copilot/readOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push(Event::PermissionRequested {
            request_id,
            title: title.clone(),
            options,
            kind: BlockKind::Permission,
            item_id,
            detail,
            native,
            approval,
            read_only,
        });
        self.set_state(
            RunState::Blocked {
                kind: BlockKind::Permission,
            },
            Some(title),
            out,
        );
    }

    /// opencode asks one request at a time, so a new one means the last was
    /// answered. For background work nothing else says so when another
    /// client answered it: the child's own updates aren't reported.
    fn settle_queued(&mut self, out: &mut Vec<Event>) {
        if self.harness != Harness::Opencode {
            return;
        }
        let (answered, open) = std::mem::take(&mut self.permissions)
            .into_iter()
            .partition(|(_, w)| self.in_background(w));
        self.permissions = open;
        for request_id in BTreeMap::into_keys(answered) {
            out.push(Event::PermissionResolved { request_id });
        }
    }

    /// Whose work a request from session `sid` about `tool_call_id` holds
    /// up. `tagged` is opencode's `_meta` for a child session's request.
    fn request_owner(&self, sid: Option<&str>, tagged: Option<&Value>, tool_call_id: Option<&str>) -> Owner {
        let child = sid
            .filter(|s| self.subagents.contains_key(*s))
            .or_else(|| str_at(tagged?, "id"))
            .or_else(|| self.opencode_child(tool_call_id?));
        if let Some(child) = child {
            return Owner::Child(Some(child.to_owned()));
        }
        let returned = tool_call_id.is_some_and(|t| {
            !self.open_tools.contains(t) && self.items.native(t).is_some_and(|n| !n.is_null())
        });
        if returned { Owner::Job } else { Owner::Turn }
    }

    /// A form elicitation (opencode's question tool), asked as an ACC
    /// question: the `questions` in its `native` are the form's fields.
    fn on_form(&mut self, id: Value, params: &Value, out: &mut Vec<Event>) {
        let schema = params.get("requestedSchema").cloned().unwrap_or(Value::Null);
        let message = str_at(params, "message").unwrap_or("").to_owned();
        let questions = elicitation::questions(&schema, &message);
        // A single choice can be answered with one of its options.
        let mut options: Vec<PermissionOption> = match questions.as_slice() {
            [q] if q["multiSelect"] != true => q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| o["label"].as_str())
                .map(|l| PermissionOption::new(l, l))
                .collect(),
            _ => Vec::new(),
        };
        options.extend([
            PermissionOption::new("decline", "Decline").with_kind(PermissionOptionKind::RejectOnce),
            PermissionOption::new("cancel", "Cancel"),
        ]);
        let mut native = params.clone();
        native["questions"] = Value::Array(questions);
        let title = if message.is_empty() {
            "Question".to_owned()
        } else {
            message
        };
        let request_id = id_key(&id);
        let sid = str_at(params, "sessionId");
        let item_id = str_at(params, "toolCallId").map(|t| self.scoped_tool(sid, t).0);
        let owner = match self.request_owner(sid, None, item_id.as_deref()) {
            // opencode names no tool call when a child asks after the prompt
            // that launched it. It withdraws a turn's own form itself.
            Owner::Turn if self.harness == Harness::Opencode && item_id.is_none() => Owner::Child(None),
            owner => owner,
        };
        self.settle_queued(out);
        self.permissions.insert(
            request_id.clone(),
            PermissionWait {
                rpc_id: id,
                tool_call_id: item_id.clone(),
                option_ids: Vec::new(),
                form: Some(schema),
                title: title.clone(),
                owner,
            },
        );
        out.push(Event::PermissionRequested {
            request_id,
            title: title.clone(),
            options,
            kind: BlockKind::Question,
            item_id,
            detail: None,
            native,
            approval: None,
            read_only: false,
        });
        self.set_state(
            RunState::Blocked {
                kind: BlockKind::Question,
            },
            Some(title),
            out,
        );
    }

    fn on_notification(&mut self, method: &str, msg: &Value, out: &mut Vec<Event>) {
        let params = msg.get("params").unwrap_or(&Value::Null);
        // The agent withdrew a request: a permission or question answered
        // elsewhere, or one its cancelled turn no longer needs.
        if method == "$/cancel_request"
            && let Some(request_id) = params.get("requestId").map(id_key)
            && self.permissions.remove(&request_id).is_some()
        {
            out.push(Event::PermissionResolved { request_id });
            self.unblock(out);
            return;
        }
        if method != "session/update" {
            out.push(Event::Native {
                kind: method.to_owned(),
                payload: params.clone(),
            });
            return;
        }
        let sid = params.get("sessionId").and_then(Value::as_str);
        // A child session the agent announced sends under its own id.
        if let Some(child) = sid.filter(|s| self.subagents.contains_key(*s)) {
            if let Some(update) = params.get("update") {
                self.on_announced_child_update(child, update, out);
            }
            return;
        }
        match (&self.session_id, sid) {
            (Some(cur), Some(sid)) if cur != sid => {
                // Updates for a session being opened can beat its response.
                let opening = self
                    .pending
                    .values()
                    .any(|p| matches!(p, Pending::NewSession | Pending::Fork));
                if opening && self.early.len() < MAX_EARLY {
                    self.early.push((sid.to_owned(), msg.clone()));
                }
                return;
            }
            (None, Some(sid)) if self.cfg.start == Start::Attach => {
                self.session_id = Some(sid.to_owned());
                out.push(Event::SessionStarted {
                    harness: self.harness,
                    native_id: sid.to_owned(),
                    model: self.opts.current_model(),
                });
            }
            _ => {}
        }
        let Some(update) = params.get("update") else {
            return;
        };
        let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
        if let Some(child) = update.pointer("/_meta/opencode~1child-session") {
            self.on_child_update(kind, child, update, out);
            return;
        }
        let root = self
            .session_id
            .clone()
            .or_else(|| sid.map(str::to_owned))
            .unwrap_or_default();
        match kind {
            "subagent_update" => self.on_subagent_update(&root, update, out),
            "session_message" | "session_message_chunk" => {
                self.on_session_message(&root, kind, update, out);
            }
            "agent_message_chunk" => self.chunk(ItemKind::AgentMessage, update, out),
            "agent_thought_chunk" => self.chunk(ItemKind::Reasoning, update, out),
            "user_message_chunk" if self.echoed_turns > 0 && !self.replaying => {}
            "user_message_chunk" => self.chunk(ItemKind::UserMessage, update, out),
            "tool_call" => self.on_tool_call(update, out),
            "tool_call_update" => self.on_tool_update(update, out),
            "available_commands_update" => {
                self.harness_commands = parse_commands(update.get("availableCommands"));
                self.rebuild_commands();
                out.push(Event::CommandsChanged);
            }
            "config_option_update" => {
                self.opts.absorb_response(update);
                self.options_changed(out);
            }
            "current_mode_update" => {
                if let Some(mode) = update.get("currentModeId").and_then(Value::as_str) {
                    self.opts.set_current_mode(mode);
                    self.options_changed(out);
                }
            }
            "session_info_update" => {
                let title = title_at(update, "title");
                // opencode: `null` once the retry starts.
                let retry = update.pointer("/_meta/opencode~1retry");
                if let Some(title) = title.clone() {
                    self.titled = true;
                    out.push(Event::TitleChanged { title });
                }
                if let Some(retry) = retry {
                    self.on_retry(retry, out);
                }
                // opencode's compaction marker, for clients that don't take
                // compaction updates (and for older opencode).
                if let Some(marker) = update.pointer("/_meta/opencode~1compaction") {
                    let error = marker.pointer("/error/message").and_then(Value::as_str);
                    self.on_compaction(str_at(marker, "status").unwrap_or(""), error, out);
                }
                if title.is_none() && retry.is_none() {
                    out.push(native(kind, update));
                }
            }
            "usage_update" => {
                let n = |k: &str| update.get(k).and_then(Value::as_u64);
                let cost = update.get("cost");
                let amount = cost.and_then(|c| c.get("amount")).and_then(Value::as_f64);
                let currency = cost.and_then(|c| str_at(c, "currency"));
                // Credits and other units (schema 1.28) are kept apart from dollars.
                let (usd, other) = match (amount, currency) {
                    (Some(a), Some("USD")) => (Some(a), None),
                    (Some(amount), Some(c)) => (
                        None,
                        Some(Cost {
                            amount,
                            currency: c.to_owned(),
                        }),
                    ),
                    _ => (None, None),
                };
                out.push(Event::Usage(Usage {
                    context_used: n("used"),
                    context_window: n("size"),
                    cost_usd: usd,
                    other_cost: other,
                    ..Usage::default()
                }));
            }
            "compaction_update" => {
                let status = str_at(update, "status").unwrap_or("");
                self.on_compaction(status, str_at(update, "error"), out);
                out.push(native(kind, update));
            }
            "notice" => {
                let title = update.get("title").and_then(Value::as_str).unwrap_or("");
                out.push(Event::Notice {
                    message: title.to_owned(),
                });
            }
            // Agents that don't send plan operations (or predate them).
            "plan" => out.push(Event::Plan(Plan::from_list(update.get("entries"), "content"))),
            "plan_update" => match plan_update(update) {
                Some(plan) => {
                    self.plans.extend(plan.id.clone());
                    out.push(Event::Plan(plan));
                }
                None => out.push(native(kind, update)),
            },
            "plan_removed" => {
                if let Some(id) = str_at(update, "planId").filter(|id| self.plans.remove(*id)) {
                    out.push(Event::PlanRemoved { id: id.to_owned() });
                }
            }
            _ => out.push(native(kind, update)),
        }
    }

    /// Marks live agent activity (also covers turns another client started).
    fn working(&mut self, out: &mut Vec<Event>) {
        if self.replaying {
            return;
        }
        self.open_turn(out);
        self.rest(RunState::Working { progress: None }, None, out);
    }

    /// A compaction's progress, from `compaction_update` or opencode's
    /// marker (`started` where the update says `in_progress`). Its summary
    /// stays in the native update; `compaction_summary_chunk`s, which only
    /// stream that summary, stay native.
    fn on_compaction(&mut self, status: &str, error: Option<&str>, out: &mut Vec<Event>) {
        if self.replaying {
            return;
        }
        match status {
            "in_progress" | "started" => self.rest(
                RunState::Working { progress: None },
                Some("Compacting".into()),
                out,
            ),
            "completed" => out.push(Event::Notice {
                message: "Conversation compacted".into(),
            }),
            "failed" => out.push(Event::Notice {
                message: match error {
                    Some(e) => format!("Compaction failed: {}", one_line(e, 200)),
                    None => "Compaction failed".into(),
                },
            }),
            _ => {}
        }
    }

    /// opencode's retry status (`_meta["opencode/retry"]`): a failed model
    /// call it will try again, or `null` once it does.
    fn on_retry(&mut self, retry: &Value, out: &mut Vec<Event>) {
        if self.replaying {
            return;
        }
        let message = (!retry.is_null()).then(|| {
            let attempt = retry.get("attempt").and_then(Value::as_u64).unwrap_or(1);
            match retry.pointer("/error/message").and_then(Value::as_str) {
                Some(e) => format!("Retrying (attempt {attempt}): {}", one_line(e, 200)),
                None => format!("Retrying (attempt {attempt})"),
            }
        });
        self.set_state(RunState::Working { progress: None }, message, out);
    }

    fn chunk(&mut self, kind: ItemKind, update: &Value, out: &mut Vec<Event>) {
        let content = update.get("content").unwrap_or(&Value::Null);
        let message_id = update.get("messageId").and_then(Value::as_str);
        if kind != ItemKind::UserMessage {
            self.working(out);
        }
        let same = self
            .open_item
            .as_ref()
            .is_some_and(|(id, k)| *k == kind && message_id.is_none_or(|m| m == id));
        if !same {
            self.close_open_item(out);
            if kind == ItemKind::UserMessage {
                self.history_next += 1;
                self.turn_open = true;
            }
            let id = message_id.map_or_else(
                || {
                    self.item_seq += 1;
                    format!("item-{}", self.item_seq)
                },
                str::to_owned,
            );
            self.items.start(id.clone(), kind, None, Value::Null, out);
            self.open_item = Some((id, kind));
        }
        let Some((id, _)) = &self.open_item else { return };
        match content.get("text").and_then(Value::as_str) {
            Some(text) if content.get("type").and_then(Value::as_str) == Some("text") => {
                let text = match self.cfg.system_prompt.as_deref() {
                    Some(system) if kind == ItemKind::UserMessage => strip_system_prompt(system, text),
                    _ => text,
                };
                self.items.delta(id.clone(), text.to_owned(), out);
            }
            // Images, audio and resources ride along as updates to the item.
            _ => self.items.update(id.clone(), content.clone(), out),
        }
    }

    fn close_open_item(&mut self, out: &mut Vec<Event>) {
        if let Some((id, _)) = self.open_item.take() {
            self.items.complete(id, Value::Null, out);
        }
    }

    fn start_tool(
        &mut self,
        id: String,
        update: &Value,
        parent: Option<(String, String)>,
        out: &mut Vec<Event>,
    ) {
        let parent = parent.or_else(|| self.prefixed_child(&id));
        match &parent {
            Some((child, _)) => self.close_child_item(child, out),
            None => self.close_open_item(out),
        }
        let kind = if crate::item::acp_is_subagent(update) {
            self.note_subagent(&id, parent.as_ref().map(|(c, _)| c.clone()));
            ItemKind::Subagent
        } else {
            crate::item::acp_tool_kind(update)
        };
        self.open_tools.insert(id.clone());
        self.items
            .start(id, kind, parent.map(|(_, item)| item), strip_tag(update), out);
    }

    fn on_tool_call(&mut self, update: &Value, out: &mut Vec<Event>) {
        let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
            out.push(native("tool_call", update));
            return;
        };
        if self.on_detached_tool(id, update, out) {
            return;
        }
        self.working(out);
        let before = self.reviewed(id);
        if self.open_tools.contains(id) {
            self.upgrade_to_subagent(id, update, None, out);
            self.items.update(id.to_owned(), strip_tag(update), out);
        } else {
            self.start_tool(id.to_owned(), update, None, out);
        }
        self.note_approval(id, before, self.approval_of(update), out);
        self.note_session_refs(id, update);
        self.finish_tool_if_done(id, update, out);
    }

    fn on_tool_update(&mut self, update: &Value, out: &mut Vec<Event>) {
        let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
            out.push(native("tool_call_update", update));
            return;
        };
        self.resolve_permissions_for(id, update, out);
        if self.on_detached_tool(id, update, out) || self.on_finished_tool(id, update, out) {
            return;
        }
        self.working(out);
        let before = self.reviewed(id);
        if !self.open_tools.contains(id) {
            self.start_tool(id.to_owned(), update, None, out);
        } else {
            self.upgrade_to_subagent(id, update, None, out);
            if !is_final(update) {
                self.items.update(id.to_owned(), strip_tag(update), out);
            }
        }
        self.note_approval(id, before, self.approval_of(update), out);
        self.note_session_refs(id, update);
        self.finish_tool_if_done(id, update, out);
    }

    /// Antigravity's auto review of a tool call or permission request, read
    /// once `initialize` advertised it (or when attached, with no
    /// `initialize` of ours to read it from).
    fn approval_of(&self, v: &Value) -> Option<Approval> {
        if self.auto_review || self.cfg.start == Start::Attach {
            auto_review(v)
        } else {
            None
        }
    }

    /// The approval tool item `id`'s frames carried so far.
    fn reviewed(&self, id: &str) -> Option<Approval> {
        self.approval_of(self.items.native(id)?)
    }

    /// Reports `approval` for tool item `id`, unless its frames said so
    /// already (`before`): agy repeats it on the request.
    fn note_approval(
        &self,
        id: &str,
        before: Option<Approval>,
        approval: Option<Approval>,
        out: &mut Vec<Event>,
    ) {
        if let Some(approval) = approval.filter(|a| before.as_ref() != Some(a)) {
            out.push(Event::ItemApproval {
                id: id.to_owned(),
                approval,
            });
        }
    }

    /// Progress on a tool call means its permission was answered, possibly
    /// by another client sharing this agent. Not a question: its tool call
    /// runs on while it waits. Nor when the call moved to the background
    /// (opencode: `rawOutput.metadata.jobID`): the job still waits for it.
    fn resolve_permissions_for(&mut self, id: &str, update: &Value, out: &mut Vec<Event>) {
        if is_final(update)
            && update
                .pointer("/rawOutput/metadata/jobID")
                .is_some_and(Value::is_string)
        {
            for w in self.permissions.values_mut() {
                if w.tool_call_id.as_deref() == Some(id) && matches!(w.owner, Owner::Turn) {
                    w.owner = Owner::Job;
                }
            }
            return;
        }
        let answered: Vec<String> = self
            .permissions
            .iter()
            .filter(|(_, w)| w.form.is_none() && w.tool_call_id.as_deref() == Some(id))
            .map(|(k, _)| k.clone())
            .collect();
        for request_id in answered {
            self.permissions.remove(&request_id);
            out.push(Event::PermissionResolved { request_id });
        }
    }

    /// A report on a tool call that outlived its cancelled turn: it updates
    /// its item, and leaves the run state alone.
    fn on_detached_tool(&mut self, id: &str, update: &Value, out: &mut Vec<Event>) -> bool {
        if !self.detached_tools.contains(id) {
            return false;
        }
        if is_final(update) {
            self.detached_tools.remove(id);
            self.items.complete(id.to_owned(), strip_tag(update), out);
        } else {
            self.items.update(id.to_owned(), strip_tag(update), out);
        }
        true
    }

    /// A final report on a tool call that already finished, after its turn
    /// ended: Antigravity 1.5.25 closes a cancelled call as `failed`, replies
    /// `cancelled`, then reports the call again with its output. It
    /// completes the item again, and leaves the run state alone.
    fn on_finished_tool(&mut self, id: &str, update: &Value, out: &mut Vec<Event>) -> bool {
        let finished = !self.turn_open
            && is_final(update)
            && !self.open_tools.contains(id)
            && !self.background_runs.contains_key(id)
            && self.items.native(id).is_some();
        if finished {
            self.items.complete(id.to_owned(), strip_tag(update), out);
        }
        finished
    }

    fn finish_tool_if_done(&mut self, id: &str, update: &Value, out: &mut Vec<Event>) {
        if is_final(update) && self.open_tools.remove(id) {
            if self.subagent_tools.contains(id) && runs_in_background(update) {
                return self.run_in_background(id, update, out);
            }
            // A finished subagent: its child session's last message is done.
            let children: Vec<String> = self
                .child_sessions
                .iter()
                .filter(|(_, item)| *item == id)
                .map(|(c, _)| c.clone())
                .collect();
            let claimed = !children.is_empty();
            for child in children {
                self.close_child_item(&child, out);
            }
            // `run_workflow` returns when its agents are done; only
            // `invoke_subagent` returns before its child's work arrives.
            let returns_early = self
                .items
                .native(id)
                .and_then(|n| str_at(n, "name"))
                .is_some_and(|n| n == "invoke_subagent");
            if !claimed && returns_early && self.unclaimed_subagents.iter().any(|(t, _)| t == id) {
                self.returned_subagents.push(id.to_owned());
            }
            self.unclaimed_subagents.retain(|(t, _)| t != id);
            self.items.complete(id.to_owned(), strip_tag(update), out);
        }
    }

    fn set_state(&mut self, state: RunState, message: Option<String>, out: &mut Vec<Event>) {
        let next = (state, message);
        if self.state.as_ref() == Some(&next) {
            return;
        }
        let (state, message) = next.clone();
        self.state = Some(next);
        out.push(Event::StateChanged(SessionState {
            state,
            message,
            source: StateSource::Native,
            // Drivers have no clock; the session layer stamps it on receipt.
            observed_at_ms: 0,
        }));
    }

    fn options_changed(&mut self, out: &mut Vec<Event>) {
        self.opts.rebuild(self.harness);
        out.push(Event::OptionsChanged);
        self.refresh_palette(out);
    }

    /// Rebuilds the palette after the options changed, reporting it when
    /// pickers came or went.
    fn refresh_palette(&mut self, out: &mut Vec<Event>) {
        let before: Vec<String> = self.commands.iter().map(|c| c.name.clone()).collect();
        self.rebuild_commands();
        if self.commands.iter().map(|c| &c.name).ne(before.iter()) {
            out.push(Event::CommandsChanged);
        }
    }

    /// Harness commands first, then ACC's canonical ones the harness lacks,
    /// then pickers for the options the agent reports.
    fn rebuild_commands(&mut self) {
        let mut all = self.harness_commands.clone();
        // TUI builtins the agent does not advertise over ACP (Cursor skills-
        // only updates; sparse opencode lists). Overlay without replacing ads.
        for entry in static_builtins(self.harness) {
            offer(&mut all, entry);
        }
        let rpc =
            |name: &str, description: &str, method: &str| CommandEntry::rpc(name, description, None, method);
        offer(
            &mut all,
            rpc("interrupt", "Stop the current turn", "session/cancel"),
        );
        offer(&mut all, rpc("new", "Start a new session", "session/new"));
        if self.fork_session {
            offer(&mut all, rpc("fork", "Fork this session", "session/fork"));
        }
        // opencode 1.18.35 and 2.0.14 run `/compact` without listing it.
        if self.harness == Harness::Opencode {
            offer(
                &mut all,
                CommandEntry {
                    source: CommandSource::Builtin,
                    exec: Exec::Text,
                    ..rpc("compact", "Summarize the conversation to free context", "")
                },
            );
        }
        for (id, name, description) in OPTION_COMMANDS {
            let method = match self.opts.route(id) {
                Some(Route::SpawnFlag) => "restart",
                Some(Route::Config { .. }) => "session/set_config_option",
                Some(Route::LegacyMode) => "session/set_mode",
                Some(Route::LegacyModel) => "session/set_model",
                None => continue,
            };
            offer_option(
                &mut all,
                &self.opts.defs,
                id,
                CommandEntry::rpc(name, description, Some("<value>"), method),
            );
        }
        // Wire known names to option pickers even when listed as Text.
        for (id, name, _) in OPTION_COMMANDS {
            if self.opts.route(id).is_none() {
                continue;
            }
            if let Some(e) = all.iter_mut().find(|e| e.name == *name) {
                e.input = CommandInput::Option { id };
            }
        }
        if self.harness == Harness::Cursor {
            for name in ["plan", "ask"] {
                if let Some(e) = all.iter_mut().find(|e| e.name == name) {
                    e.exec = Exec::Rpc {
                        method: "session/set_mode".into(),
                    };
                }
            }
            if let Some(e) = all.iter_mut().find(|e| e.name == "summarize") {
                e.exec = Exec::Text;
            }
            if let Some(e) = all.iter_mut().find(|e| e.name == "clear") {
                e.exec = Exec::Rpc {
                    method: "session/new".into(),
                };
            }
        }
        // Upgrade static Terminal stubs once we have a live route / capability.
        for (id, name, _) in OPTION_COMMANDS {
            if self.opts.route(id).is_none() {
                continue;
            }
            if let Some(e) = all.iter_mut().find(|e| e.name == *name) {
                if matches!(e.exec, Exec::Terminal) {
                    e.exec = Exec::Rpc {
                        method: match self.opts.route(id) {
                            Some(Route::SpawnFlag) => "restart".into(),
                            Some(Route::Config { .. }) => "session/set_config_option".into(),
                            Some(Route::LegacyMode) => "session/set_mode".into(),
                            Some(Route::LegacyModel) => "session/set_model".into(),
                            None => continue,
                        },
                    };
                }
                e.input = CommandInput::Option { id };
            }
        }
        if self.fork_session
            && let Some(e) = all.iter_mut().find(|e| e.name == "fork")
        {
            e.exec = Exec::Rpc {
                method: "session/fork".into(),
            };
        }
        self.commands = all;
    }
}

impl Driver for AcpDriver {
    fn harness(&self) -> Harness {
        self.harness
    }

    fn snapshot(&self) -> Option<Value> {
        serde_json::to_value(self).ok()
    }

    fn failure(&self) -> Option<DriverError> {
        self.missing_session.clone().map(DriverError::SessionNotFound)
    }

    /// The ACP entry point. Resume happens in-protocol ([`Start::Resume`]),
    /// so `resume` doesn't change the command line.
    fn launch(&self, _resume: Option<&str>) -> LaunchSpec {
        launch_spec(
            self.harness,
            self.opts.spawn_model.as_deref(),
            self.opts.spawn_permission.as_deref(),
            self.cfg.agent.as_deref(),
        )
    }

    fn handshake(&mut self) -> Vec<u8> {
        let sent = self.pending.values().any(|p| *p == Pending::Initialize);
        if self.cfg.start == Start::Attach || self.phase != Phase::Initializing || sent {
            return Vec::new();
        }
        self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false,
                    "session": { "configOptions": { "boolean": {} }, "compaction": {} },
                    "elicitation": { "form": {} },
                    "plan": {},
                    "subagents": {},
                },
                "clientInfo": { "name": "acc", "title": "Agent Control Core", "version": crate::VERSION },
            }),
            Pending::Initialize,
        )
    }

    fn on_output(&mut self, bytes: &[u8]) -> Vec<Event> {
        let mut out = Vec::new();
        self.heard |= !bytes.is_empty();
        for frame in self.framer.feed(bytes) {
            match frame {
                Frame::Line(text) => self.handle_line(&text, &mut out),
                Frame::Oversized => out.push(Event::Unrecognized {
                    raw: format!("(line over {MAX_LINE} bytes dropped)"),
                }),
                Frame::InvalidUtf8 => out.push(Event::Unrecognized {
                    raw: "(line with invalid UTF-8 dropped)".into(),
                }),
            }
        }
        out
    }

    fn poll_transmit(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outgoing)
    }

    /// A turn the agent started without a prompt (a background shell, task
    /// or subagent woke it), or a background subagent, ends with silence:
    /// once nothing is waiting on the user and no tool call is running.
    fn quiet_after_ms(&self) -> Option<u64> {
        let woken = self.turn_open && !self.turn_running();
        let tools_run = if self.turn_running() {
            !self.open_tools.is_empty()
        } else {
            !self.open_tools.is_subset(&self.background_tools)
        };
        let held = self.replaying || !self.heard || !self.permissions.is_empty() || tools_run;
        ((woken || !self.background_runs.is_empty()) && !held).then_some(WOKEN_TURN_QUIET_MS)
    }

    fn on_quiet(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        if self.quiet_after_ms().is_none() {
            return out;
        }
        for id in std::mem::take(&mut self.background_tools) {
            if self.open_tools.remove(&id) {
                self.items.complete(id, Value::Null, &mut out);
            }
        }
        self.finish_background_runs(&mut out);
        if self.turn_open && !self.turn_running() {
            self.turn_open = false;
            self.quiet_ended = true;
            self.close_turn_items(&mut out);
            self.set_state(RunState::Done, None, &mut out);
            out.push(Event::TurnCompleted);
        } else if matches!(self.state, Some((RunState::Waiting, _))) {
            self.set_state(RunState::Done, None, &mut out);
        }
        out
    }

    fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.echoes)
    }

    /// Copilot keeps every prompt in its own event log; ACP only replays
    /// them on `session/load`, which would repeat the history to every
    /// client following the session's output.
    fn history_script(&self, native_id: &str) -> Option<String> {
        let safe = !native_id.is_empty() && native_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        (self.harness == Harness::Copilot && safe).then(|| {
            format!(
                "grep -F '\"user.message\"' \"$HOME/.copilot/session-state/{native_id}/events.jsonl\" 2>/dev/null || :\n"
            )
        })
    }

    fn on_history(&mut self, output: &str) {
        self.history = output
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v.get("type").and_then(Value::as_str) == Some("user.message"))
            .filter_map(|v| {
                let text = v.pointer("/data/content").and_then(Value::as_str)?;
                Some(match self.cfg.system_prompt.as_deref() {
                    Some(system) => strip_system_prompt(system, text).to_owned(),
                    None => text.to_owned(),
                })
            })
            .collect();
    }

    fn command(&mut self, cmd: Command) -> Result<Vec<u8>, DriverError> {
        let bytes = self.dispatch(cmd)?;
        // A permission answer, for one, is in the agent's hands now.
        self.heard &= bytes.is_empty();
        Ok(bytes)
    }

    fn commands(&self) -> &[CommandEntry] {
        &self.commands
    }

    fn options(&self) -> &[OptionDef] {
        &self.opts.defs
    }
}

#[cfg(test)]
mod tests;
