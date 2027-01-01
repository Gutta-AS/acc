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

mod elicitation;
mod options;

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

pub use options::{ConfigOption, ConfigValue};
use options::{OptionState, Route, set_config_params};

use crate::command::{
    Attachment, Command, CommandEntry, CommandInput, CommandSource, Exec, OptionDef, OptionId, offer,
    offer_option, validate_attachments,
};
use crate::driver::{Driver, DriverError};
use crate::event::{
    Approval, ApprovedBy, AuthMethod, Cost, Event, ItemId, ItemKind, PermissionOption, PermissionOptionKind,
    Plan, TerminalAuth, Usage,
};
use crate::harness::{Harness, LaunchSpec};
use crate::image::{self, ImageRef};
use crate::item::ItemFeed;
use crate::ndjson::{Frame, LineFramer};
use crate::session::SessionMcpServer;
use crate::state::{BlockKind, RunState, SessionState, StateSource};
use crate::wire::{one_line, str_at, title_at};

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

fn yes() -> bool {
    true
}

/// One entry of `initialize`'s `authMethods`, with the
/// `_meta["terminal-auth"]` hint Copilot (and Zed's convention) adds.
fn auth_method(m: &Value) -> Option<AuthMethod> {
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
fn auth_methods_compat<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<AuthMethod>, D::Error> {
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

    /// The child conversation and Subagent item of a tool call Antigravity
    /// reports for a subagent: its id is `<child conversation id>:<call id>`
    /// under the parent's session (agy 1.5.25 sends no `subagent_update`).
    /// The child's first call claims the oldest subagent call that has no
    /// child yet, running or returned in this turn.
    fn prefixed_child(&mut self, id: &str) -> Option<(String, ItemId)> {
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
    fn note_subagent(&mut self, id: &str, session: Option<String>) {
        if self.subagent_tools.insert(id.to_owned()) {
            self.unclaimed_subagents.push((id.to_owned(), session));
        }
    }

    /// A tool call first reported without what identifies it as a subagent
    /// (opencode sends the input in a later update, Cursor 2026.10.22 starts
    /// the call while the model still writes it): report its kind once
    /// everything reported so far says so.
    fn upgrade_to_subagent(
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
    fn subagent_for(&mut self, child: &str, parent_session: Option<&str>) -> Option<String> {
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

    fn on_child_update(&mut self, kind: &str, meta: &Value, update: &Value, out: &mut Vec<Event>) {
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
    fn child_update(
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
    fn on_announced_child_update(&mut self, child: &str, update: &Value, out: &mut Vec<Event>) {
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
    fn child_activity(&mut self, out: &mut Vec<Event>) {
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
    fn on_subagent_update(&mut self, owner: &str, update: &Value, out: &mut Vec<Event>) {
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
    fn show_subagent(&mut self, child: &str, announced: bool, out: &mut Vec<Event>) {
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
    fn on_session_message(&mut self, transcript: &str, kind: &str, update: &Value, out: &mut Vec<Event>) {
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
    fn message_role(&self, transcript: &str, msg: &SessionMessage) -> Option<(String, &'static str)> {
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
    fn note_session_refs(&mut self, id: &str, update: &Value) {
        let taken = session_refs(update)
            .iter()
            .any(|c| self.child_sessions.get(c).is_some_and(|item| item != id));
        if taken {
            self.unclaimed_subagents.retain(|(t, _)| t != id);
        }
    }

    /// The item key of tool call `tool_call_id` in session `sid`: scoped to
    /// the child when the session is an announced child, and the child.
    fn scoped_tool(&self, sid: Option<&str>, tool_call_id: &str) -> (String, Option<(String, ItemId)>) {
        match sid.and_then(|s| self.subagents.get(s).map(|c| (s, c))) {
            Some((s, c)) => (
                format!("{s}/{tool_call_id}"),
                Some((s.to_owned(), c.item.clone())),
            ),
            None => (tool_call_id.to_owned(), None),
        }
    }

    fn close_child_item(&mut self, child: &str, out: &mut Vec<Event>) {
        if let Some((id, _)) = self.child_open.remove(child) {
            self.items.complete(id, Value::Null, out);
        }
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

    /// A subagent call that returned while its child runs on (opencode
    /// 2.3): its item stays running, the child's updates that follow are
    /// shown under it, and it completes with the child's last message once
    /// the child goes quiet. The call's own result only says it started.
    fn run_in_background(&mut self, id: &str, update: &Value, out: &mut Vec<Event>) {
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
    fn finish_background_runs(&mut self, out: &mut Vec<Event>) {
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

/// Built-in TUI slash commands ACP does not list (or under-lists).
fn static_builtins(harness: Harness) -> Vec<CommandEntry> {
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

fn normalize_permission(harness: Harness, raw: &str) -> String {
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
const OPTION_COMMANDS: [(OptionId, &str, &str); 4] = [
    (OptionId::Model, "model", "Choose the model"),
    (OptionId::Effort, "effort", "Choose reasoning effort"),
    (OptionId::Mode, "mode", "Choose the agent mode"),
    (
        OptionId::Permission,
        "permissions",
        "Choose what the agent may do without asking",
    ),
];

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

impl AcpDriver {
    /// Runs a palette entry: ACC's own entries map to their commands, the
    /// agent's are sent as `/name args` prompt text.
    fn invoke(&mut self, name: &str, args: &str) -> Result<Vec<u8>, DriverError> {
        let name = name.trim_start_matches('/');
        let entry = self.commands.iter().find(|e| e.name == name);
        if entry.is_some_and(|e| e.exec == Exec::Terminal) {
            return Err(self.unsupported("this command outside its terminal UI"));
        }
        match name {
            "interrupt" => self.command(Command::Interrupt),
            "new" | "clear" => self.command(Command::New),
            "fork" => self.command(Command::Fork),
            "summarize" if self.harness == Harness::Cursor => self.command(Command::Compact {
                hint: Some(args.to_owned()).filter(|a| !a.trim().is_empty()),
            }),
            "plan" | "ask" if self.harness == Harness::Cursor => self.command(Command::SetOption {
                id: OptionId::Mode,
                value: name.to_owned(),
            }),
            // An option picker the agent doesn't list as its own command.
            _ if entry.is_some_and(|e| matches!(e.input, CommandInput::Option { .. }))
                && let Some((id, ..)) = OPTION_COMMANDS.iter().find(|(_, n, _)| *n == name) =>
            {
                let value = args.trim();
                if value.is_empty() {
                    return Err(DriverError::MissingArgument("a value"));
                }
                self.command(Command::SetOption {
                    id: *id,
                    value: value.to_owned(),
                })
            }
            "compact" if self.harness == Harness::Opencode => self.command(Command::Compact {
                hint: Some(args.to_owned()).filter(|a| !a.trim().is_empty()),
            }),
            _ if self.harness_commands.iter().any(|c| c.name == name)
                || entry.is_some_and(|e| e.exec == Exec::Text) =>
            {
                let text = if args.is_empty() {
                    format!("/{name}")
                } else {
                    format!("/{name} {args}")
                };
                self.prompt(&text, &[])
            }
            _ => Err(DriverError::InvalidOption(name.to_owned())),
        }
    }

    /// `cfg.model` for a session just opened. Cursor, Copilot and Vibe already
    /// got it at launch (see [`launch_spec`]); for agents that only take the
    /// model as a config option or legacy field (opencode), nothing applies it
    /// otherwise, so every new session falls back to the agent's own default
    /// instead of what the caller asked for.
    fn apply_startup_model(&mut self) -> Vec<u8> {
        if self.harness == Harness::Vibe {
            return Vec::new();
        }
        let Some(model) = self.cfg.model.clone() else {
            return Vec::new();
        };
        if self.opts.current_model().as_deref() == Some(model.as_str()) {
            return Vec::new();
        }
        self.set_option(OptionId::Model, model).unwrap_or_default()
    }

    /// Copilot's `allow_all` is a live config option; honour launch permission.
    fn apply_startup_permission(&mut self) -> Vec<u8> {
        if self.harness == Harness::Antigravity {
            return self.apply_antigravity_mode();
        }
        if self.harness == Harness::Vibe {
            return self.apply_vibe_startup();
        }
        if self.harness != Harness::Copilot {
            return Vec::new();
        }
        let Some(raw) = self.cfg.permission.clone() else {
            return Vec::new();
        };
        let on = matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "auto" | "yolo" | "allow_all" | "allow-all" | "on" | "true"
        );
        let value = if on { "true" } else { "false" };
        if self
            .opts
            .defs
            .iter()
            .find(|d| d.id == OptionId::Permission)
            .and_then(|d| d.current.as_deref())
            == Some(value)
        {
            return Vec::new();
        }
        self.set_option(OptionId::Permission, value.into())
            .unwrap_or_default()
    }

    /// agy defaults new sessions to Auto (1.5.7), which edits files and runs
    /// sandboxed commands without a permission request. Start in the mode
    /// the caller asked for, or `default` when none, so acc's permission
    /// policy sees every request.
    fn apply_antigravity_mode(&mut self) -> Vec<u8> {
        let want = self
            .cfg
            .permission
            .as_deref()
            .map_or_else(|| "default".to_owned(), |p| normalize_permission(self.harness, p));
        let Some(def) = self.opts.defs.iter().find(|d| d.id == OptionId::Mode) else {
            return Vec::new();
        };
        if def.current.as_deref() == Some(want.as_str()) || !def.values.contains(&want) {
            return Vec::new();
        }
        self.set_option(OptionId::Mode, want).unwrap_or_default()
    }

    /// Mistral Vibe exposes approval policy as ACP `mode` (`ask`,
    /// `accept-edits`, `smart-approve`, `auto-approve`) and custom agents as
    /// the `agent` config option. Honour any launch `permission` / `agent`
    /// once the session opens.
    fn apply_vibe_startup(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(raw) = self.cfg.permission.clone() {
            let want = normalize_permission(self.harness, &raw);
            let apply = self
                .opts
                .defs
                .iter()
                .find(|d| d.id == OptionId::Mode)
                .is_some_and(|def| {
                    def.current.as_deref() != Some(want.as_str()) && def.values.contains(&want)
                });
            if apply && let Ok(bytes) = self.set_option(OptionId::Mode, want) {
                out.extend(bytes);
            }
        }
        if let Some(agent) = self
            .cfg
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_owned)
        {
            let apply = self.opts.config.iter().any(|opt| {
                opt.id == "agent"
                    && matches!(
                        &opt.value,
                        ConfigValue::Select { current, choices }
                            if current != &agent && choices.iter().any(|(v, _)| v == &agent)
                    )
            });
            if apply && let Ok(bytes) = self.set_config("agent", &agent) {
                out.extend(bytes);
            }
        }
        out
    }

    fn set_option(&mut self, id: OptionId, value: String) -> Result<Vec<u8>, DriverError> {
        let route = self
            .opts
            .route(id)
            .cloned()
            .ok_or_else(|| self.unsupported("this option"))?;
        // Cursor takes a model at spawn; remember it for the next restart
        // whether or not the live switch below is honoured.
        if self.harness == Harness::Cursor && id == OptionId::Model {
            self.opts.spawn_model = Some(value.clone());
            self.opts.rebuild(self.harness);
        }
        if matches!(self.harness, Harness::Cursor | Harness::Opencode) && id == OptionId::Permission {
            self.opts.spawn_permission = Some(normalize_permission(self.harness, &value));
            self.cfg.permission = self.opts.spawn_permission.clone();
            self.opts.rebuild(self.harness);
            self.rebuild_commands();
        }
        match route {
            Route::SpawnFlag => Ok(Vec::new()),
            Route::Config { config_id, boolean } => {
                let sid = self.require_session()?;
                let params = set_config_params(&sid, &config_id, &value, boolean);
                Ok(self.request("session/set_config_option", params, Pending::SetConfig))
            }
            Route::LegacyMode => {
                let sid = self.require_session()?;
                Ok(self.request(
                    "session/set_mode",
                    json!({ "sessionId": sid, "modeId": value }),
                    Pending::SetMode { mode: value },
                ))
            }
            Route::LegacyModel => {
                let sid = self.require_session()?;
                Ok(self.request(
                    "session/set_model",
                    json!({ "sessionId": sid, "modelId": value }),
                    Pending::SetModel { model: value },
                ))
            }
        }
    }
}

pub use crate::harness::acp_launch_spec as launch_spec;

/// The content blocks of a prompt: text, then images. An image-only prompt
/// carries no text block.
impl AcpDriver {
    /// [`Driver::command`], before it notes that the agent has the next move.
    fn dispatch(&mut self, cmd: Command) -> Result<Vec<u8>, DriverError> {
        match cmd {
            Command::Prompt {
                text, attachments, ..
            } => {
                validate_attachments(&attachments)?;
                // No session yet (still handshaking, opening, or waiting on
                // auth), or switching to a new/forked session: hold the prompt
                // instead of dropping it or sending it to the old session,
                // and flush it the moment the new session opens.
                let opening = self
                    .pending
                    .values()
                    .any(|p| matches!(p, Pending::NewSession | Pending::Fork));
                if (self.session_id.is_none() || self.switching || opening) && self.phase != Phase::Failed {
                    self.queued_prompts.push((text, attachments));
                    return Ok(Vec::new());
                }
                self.try_prompt(text, attachments)
            }
            Command::Interrupt => {
                let sid = self.require_session()?;
                // The spec requires answering open permission requests with
                // `cancelled` once the client cancels. Cancelling only stops
                // the turn, so background work keeps its requests; if the
                // agent stopped it too, it withdraws them.
                for (request_id, wait) in self.take_turn_requests() {
                    self.echoes.push(Event::PermissionResolved { request_id });
                    if wait.form.is_some() {
                        self.answer_form(wait.rpc_id, "cancel", None);
                    } else {
                        self.answer_permission(wait.rpc_id, json!({ "outcome": "cancelled" }));
                    }
                }
                let mut bytes = std::mem::take(&mut self.outgoing);
                bytes.extend(Self::notification("session/cancel", json!({ "sessionId": sid })));
                Ok(bytes)
            }
            Command::New => {
                if self.phase == Phase::Initializing || self.phase == Phase::Failed {
                    return Err(DriverError::NotStarted);
                }
                self.check_http_mcp()?;
                // Free the session left behind; the agent keeps it on disk.
                let mut bytes = match self.session_id.clone() {
                    Some(sid) if self.close_session => {
                        self.closed_session = Some(sid.clone());
                        self.request("session/close", json!({ "sessionId": sid }), Pending::Close)
                    }
                    _ => Vec::new(),
                };
                // The new session keeps the launch system prompt.
                let params = self.session_params(None);
                self.switching = true;
                bytes.extend(self.request("session/new", params, Pending::NewSession));
                Ok(bytes)
            }
            Command::Fork => {
                if !self.fork_session {
                    return Err(self.unsupported("fork"));
                }
                let sid = self.require_session()?;
                self.check_http_mcp()?;
                let params = self.session_params(Some(&sid));
                self.switching = true;
                Ok(self.request("session/fork", params, Pending::Fork))
            }
            Command::Compact { hint } => self.slash(
                &["compact", "summarize", "compress"],
                hint.as_deref().unwrap_or(""),
                "compact",
            ),
            Command::Rename { name } if self.set_title => {
                let sid = self.require_session()?;
                Ok(self.request(
                    "session/set_title",
                    json!({ "sessionId": sid, "title": name }),
                    Pending::SetTitle { title: name },
                ))
            }
            Command::Rename { name } => self.slash(&["rename"], &name, "rename"),
            Command::Review => self.slash(&["review"], "", "review"),
            Command::Shell { .. } => Err(self.unsupported("shell commands")),
            Command::Invoke { name, args } => self.invoke(&name, &args),
            Command::Authenticate { method_id } => {
                if self.phase == Phase::Initializing || self.phase == Phase::Failed {
                    return Err(DriverError::NotStarted);
                }
                if !self.auth_methods.iter().any(|m| m.id == method_id) {
                    return Err(DriverError::InvalidOption(method_id));
                }
                Ok(self.authenticate(&method_id))
            }
            // ACP agents push commands, options and usage as they change;
            // there is nothing to ask for.
            Command::Refresh => Ok(Vec::new()),
            Command::Handoff { .. } => Err(self.unsupported("handoff without a relaunch")),
            Command::SwitchAccount { .. } => Err(self.unsupported("an account switch without a relaunch")),
            Command::SetOption { id, value } => self.set_option(id, value),
            Command::AnswerPermission {
                request_id,
                option_id,
            } => {
                let wait = self
                    .permissions
                    .remove(&request_id)
                    .ok_or_else(|| DriverError::UnknownRequest(request_id.clone()))?;
                if wait.form.is_none() && !wait.option_ids.is_empty() && !wait.option_ids.contains(&option_id)
                {
                    self.permissions.insert(request_id.clone(), wait);
                    return Err(DriverError::InvalidOption(option_id));
                }
                // The state leaves `blocked` on the agent's next update,
                // which may be long in coming from background work.
                if self.in_background(&wait) {
                    let mut out = std::mem::take(&mut self.echoes);
                    self.unblock(&mut out);
                    self.echoes = out;
                }
                if let Some(schema) = &wait.form {
                    match option_id.as_str() {
                        "decline" | "cancel" => self.answer_form(wait.rpc_id, &option_id, None),
                        _ => {
                            let answers = crate::question::decode(&option_id);
                            let content = elicitation::content(schema, &answers);
                            self.answer_form(wait.rpc_id, "accept", Some(content));
                        }
                    }
                    return Ok(std::mem::take(&mut self.outgoing));
                }
                self.answer_permission(
                    wait.rpc_id,
                    json!({ "outcome": "selected", "optionId": option_id }),
                );
                Ok(std::mem::take(&mut self.outgoing))
            }
        }
    }
}

fn prompt_blocks(text: &str, attachments: &[Attachment]) -> Vec<Value> {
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
enum Injection {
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
fn inject_system_prompt(system: &str, text: &str) -> String {
    format!("<system-prompt>\n{system}\n</system-prompt>\n\n{text}")
}

/// `text` without the system prompt [`inject_system_prompt`] put ahead of
/// it, so a replayed or repeated first prompt shows as the user wrote it.
fn strip_system_prompt<'a>(system: &str, text: &'a str) -> &'a str {
    let head = inject_system_prompt(system, "");
    text.strip_prefix(head.as_str()).unwrap_or(text)
}

/// `native` holds the prompt's image refs ([`image::native`]).
fn push_prompt(items: &mut ItemFeed, id: ItemId, text: &str, native: Value, out: &mut Vec<Event>) {
    items.start(id.clone(), ItemKind::UserMessage, None, native, out);
    items.delta(id.clone(), text.to_owned(), out);
    items.complete(id, Value::Null, out);
}

/// Reports the `usage` of a `session/prompt` reply, if it has one.
fn push_usage(r: &Value, out: &mut Vec<Event>) {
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

fn attachment_refs(attachments: &[Attachment]) -> Value {
    image::native(
        &attachments
            .iter()
            .map(ImageRef::of_attachment)
            .collect::<Vec<_>>(),
    )
}

fn line(v: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(v).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// JSON-RPC ids may be strings or numbers; both map to one string key.
fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A tool call whose result says its work goes on: opencode 2.3's
/// background subagents (`rawOutput.metadata.status: "running"`).
fn runs_in_background(update: &Value) -> bool {
    update
        .pointer("/rawOutput/metadata/status")
        .and_then(Value::as_str)
        == Some("running")
}

fn is_final(update: &Value) -> bool {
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
fn auto_review(v: &Value) -> Option<Approval> {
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
fn without_empty_input(tool: &Value) -> Value {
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
fn strip_tag(update: &Value) -> Value {
    let mut v = update.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("sessionUpdate");
    }
    v
}

/// A `plan_update`'s plan: `items` (entries) or `markdown`, keyed by its
/// `planId`. `None` for a plan without an id or of a type acc doesn't know.
fn plan_update(update: &Value) -> Option<Plan> {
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
fn session_refs(update: &Value) -> Vec<String> {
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
fn block_text(block: &Value) -> Option<&str> {
    (str_at(block, "type") == Some("text"))
        .then(|| block.get("text").and_then(Value::as_str))
        .flatten()
}

fn native(kind: &str, update: &Value) -> Event {
    Event::Native {
        kind: kind.to_owned(),
        payload: strip_tag(update),
    }
}

/// `availableCommands` entries; ACP doesn't say which are built in or skills.
fn parse_commands(list: Option<&Value>) -> Vec<CommandEntry> {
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
fn quota_reached(message: String) -> String {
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
fn with_provider_detail(mut message: String, data: Option<&Value>) -> String {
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
fn delay(secs: u64) -> String {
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
fn reset_time(s: &str) -> Option<String> {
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

#[cfg(test)]
mod tests;
