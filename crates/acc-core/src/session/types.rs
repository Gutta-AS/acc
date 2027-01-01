//! Session request, spec, update, permission, and error types.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::command::Attachment;
use crate::driver::DriverError;
use crate::event::{Approval, Event, ItemId, PermissionOption};
use crate::harness::{Harness, LaunchSpec, Launcher};
use crate::item::ItemDetail;
use crate::sandbox::Sandbox;
use crate::state::BlockKind;
use crate::transcript::ItemChange;

/// Version of the `spec.json` format.
pub const SPEC_VERSION: u32 = 1;

/// Version of [`Session::snapshot`]. Bump it whenever a driver's state
/// changes meaning without changing shape; older snapshots are then refused.
pub const SNAPSHOT_VERSION: u32 = 4;

/// What to start. Omitted fields take their defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LaunchRequest {
    pub harness: Option<Harness>,
    /// Working directory on the host. Absolute for ACP harnesses (Cursor,
    /// Copilot, opencode); see [`resolve_dir_script`].
    pub cwd: String,
    pub model: Option<String>,
    /// Permission / yolo mode for the harness: Claude permission mode, Codex
    /// permission profile (`:workspace`) or approval policy (`never`), Cursor
    /// `yolo`/`auto-review`, opencode `auto`, Copilot `allow_all`.
    pub permission: Option<String>,
    /// Agent persona to start with (Copilot `--agent`); other harnesses
    /// ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Harness session to resume (Claude session id, Codex thread id, ACP
    /// session id, pi session file).
    pub resume: Option<String>,
    /// With `resume`: continue in a new session forked from it.
    pub fork: bool,
    pub title: Option<String>,
    /// First prompt, sent as soon as the harness can take it.
    pub prompt: Option<String>,
    /// Images sent with the first prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// The session this one continues (fork) or replaces (restart).
    pub parent: Option<String>,
    /// Set when the new session replaces `parent`, which should be stopped.
    pub replaces_parent: bool,
    /// Notes the embedder keeps with the session (where it came from, say).
    /// Stored in `spec.json` and carried over to relaunches.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Start the harness inside a wrapper, from another executable or with
    /// extra flags.
    #[serde(default)]
    pub launcher: Option<Launcher>,
    /// The git worktree `cwd` is in, made with
    /// [`crate::worktree::add_script`], so the session can show, merge and
    /// discard its changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Confine the harness (see [`crate::sandbox`]). `Some(Sandbox::default())`
    /// is the opinionated preset; `None` runs it unconfined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
    /// With `sandbox`: a host that can't apply it (no `bwrap`, user
    /// namespaces blocked, no `sandbox-exec`) fails the launch with
    /// [`crate::detached::EXIT_NO_SANDBOX`] instead of starting the harness
    /// unconfined. Kept in `spec.json` and carried over to relaunches.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_sandbox: bool,
    /// Claude only: a tool call that would wait on a permission prompt is
    /// denied and the turn continues (`permissions.denyInsteadOfPrompting`),
    /// for sessions nobody is watching.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deny_instead_of_prompting: bool,
    /// Instructions added to the harness's own system prompt for this
    /// session (always append, never replace). Claude and pi take it as
    /// `--append-system-prompt`, Codex as the thread's developer
    /// instructions, ACP agents as `systemPrompt` when they advertise it
    /// and ahead of a new session's first prompt when they don't (with an
    /// [`crate::Event::Notice`]). Kept in `spec.json`
    /// and carried over to relaunches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// Ask the agent to keep a to-do list, so [`Session::progress`] has a
    /// plan to show: one sentence ([`crate::progress::ASK_FOR_PLAN`]) after
    /// `system_prompt`, through the same channel. Claude also gets its task
    /// tools allowed (`claude -p` leaves them out otherwise). An ACP agent
    /// that can't take a system prompt runs without it and says so in a
    /// Notice; it never fails a launch. pi has no to-do tool and is not
    /// asked. Kept in `spec.json` and carried over to relaunches.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_for_plan: bool,
    /// MCP servers for this session only, next to the ones the harness has
    /// configured: Claude takes them as `--mcp-config`, Codex as `config`
    /// overrides of the thread (`mcp_servers.<name>`), ACP agents in
    /// `mcpServers` when the session opens, pi (0.99 and later) through an
    /// extension that registers them (`-e`, see
    /// [`crate::detached::PI_MCP_EXTENSION`]). HTTP servers fail the launch
    /// on pi, and fail the session on an ACP agent that doesn't advertise
    /// `mcpCapabilities.http`. Kept in `spec.json` and carried over to
    /// relaunches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<SessionMcpServer>,
    /// Spend cap for this session, passed to the harness as its own launch
    /// flag: Claude `--max-budget-usd` (USD), Copilot `--max-ai-credits`
    /// (credits). A cap in a unit the harness doesn't count in, and every
    /// other harness, can't launch. Kept in `spec.json` and carried over to
    /// relaunches; a handoff keeps it only if the new harness counts in the
    /// same unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_cap: Option<SpendCap>,
    /// Snapshot the working tree at the edges of each turn (see
    /// [`crate::checkpoint`]). Kept in `spec.json` and carried over to
    /// relaunches and handoffs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checkpoints: bool,
    /// The account profile to run under (see `acc-accounts`): the harness
    /// is pointed at `~/.acc/a/<harness>/<name>/` through its own config
    /// directory variable ([`Harness::config_dir_env`]). `None` runs it
    /// under its default login. Kept in `spec.json` and carried over to
    /// revivals and relaunches; never a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Set by [`Command::SwitchAccount`]'s relaunch only: Claude resumes a
    /// session another account started (`--allow-account-switch`), which
    /// it otherwise refuses. Not stored.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_account_switch: bool,
}

/// A session's spend cap (see [`LaunchRequest::spend_cap`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpendCap {
    /// Greater than zero.
    pub amount: f64,
    pub unit: SpendUnit,
}

/// What a [`SpendCap`] counts in, as [`crate::event::Usage::other_cost`]
/// keeps dollars and a harness's own credits apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendUnit {
    Usd,
    /// The harness's own credits (Copilot AI credits).
    Credits,
}

impl SpendCap {
    /// The harness's launch flag for this cap, `None` when it can't take a
    /// cap in this unit.
    pub(super) fn flag(&self, harness: Harness) -> Option<String> {
        match (harness, self.unit) {
            (Harness::Claude, SpendUnit::Usd) => Some(format!("--max-budget-usd={}", self.amount)),
            (Harness::Copilot, SpendUnit::Credits) => Some(format!("--max-ai-credits={}", self.amount)),
            _ => None,
        }
    }
}

/// An MCP server for one session (see [`LaunchRequest::mcp_servers`]):
/// stdio (`command`, `args`, `env`) or streamable HTTP (`url`, `headers`),
/// exactly one of `command` and `url`. In JSON the unused form's fields are
/// left out: `{"name", "command", "args"?, "env"?}` or
/// `{"name", "url", "headers"?}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMcpServer {
    /// 1-64 of `A-Z a-z 0-9 _ -`; the harness prefixes its tools with it.
    pub name: String,
    /// The stdio server's program; empty for an HTTP server.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The HTTP server's endpoint (`http://` or `https://`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Headers sent with every request to `url` (an `Authorization` token,
    /// say). Claude reads them from a file only the user can read, never
    /// from its command line.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl SessionMcpServer {
    /// Whether this is an HTTP server (`url`) rather than a stdio one.
    pub fn is_http(&self) -> bool {
        self.url.is_some()
    }

    pub(super) fn valid(&self) -> bool {
        let name_ok = (1..=64).contains(&self.name.len())
            && self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        let form_ok = match &self.url {
            None => !self.command.trim().is_empty() && self.headers.is_empty(),
            Some(url) => {
                self.command.is_empty()
                    && self.args.is_empty()
                    && self.env.is_empty()
                    && (url.starts_with("http://") || url.starts_with("https://"))
                    && !url.contains(char::is_whitespace)
            }
        };
        name_ok && form_ok
    }

    /// The `mcpServers` entry Claude's config takes: `{command, args, env}`,
    /// or `{type: "http", url, headers}`.
    pub fn config(&self) -> serde_json::Value {
        match &self.url {
            Some(url) => serde_json::json!({ "type": "http", "url": url, "headers": self.headers }),
            None => serde_json::json!({ "command": self.command, "args": self.args, "env": self.env }),
        }
    }

    /// The `mcp_servers.<name>` table Codex's config takes: `{command, args,
    /// env}`, or `{url, http_headers}`.
    pub fn codex_config(&self) -> serde_json::Value {
        match &self.url {
            Some(url) => serde_json::json!({ "url": url, "http_headers": self.headers }),
            None => self.config(),
        }
    }

    /// The ACP `McpServer`: stdio with env as `{name, value}` pairs, or
    /// `http` with headers the same way.
    pub fn acp(&self) -> serde_json::Value {
        let pairs = |m: &BTreeMap<String, String>| -> Vec<serde_json::Value> {
            m.iter()
                .map(|(name, value)| serde_json::json!({ "name": name, "value": value }))
                .collect()
        };
        match &self.url {
            Some(url) => serde_json::json!({
                "type": "http", "name": self.name, "url": url, "headers": pairs(&self.headers),
            }),
            None => serde_json::json!({
                "name": self.name, "command": self.command, "args": self.args, "env": pairs(&self.env),
            }),
        }
    }
}

/// Whether `harness` may take session MCP servers over HTTP. Claude and
/// Codex always do. ACP agents do when they advertise
/// `mcpCapabilities.http`, which only `initialize` tells, so the ACP driver
/// checks it there and fails the session instead of opening it without the
/// server. pi's extension takes stdio ones only, so for pi an HTTP server
/// fails the launch rather than being dropped.
pub(super) fn takes_http_mcp(harness: Harness) -> bool {
    harness != Harness::Pi
}

/// Claude's config for these servers (`{"mcpServers": {...}}`), which the
/// launch writes to the session's `mcp.json`, readable by the user only.
pub(super) fn claude_mcp_json(servers: &[SessionMcpServer]) -> String {
    let map: serde_json::Map<String, serde_json::Value> =
        servers.iter().map(|s| (s.name.clone(), s.config())).collect();
    serde_json::json!({ "mcpServers": map }).to_string()
}

/// pi's arguments and environment for these servers: the extension that
/// registers them ([`crate::detached::PI_MCP_EXTENSION`], which the launch
/// script writes) and the servers as `mcpServers` entries for it.
pub(super) fn pi_mcp_launch(servers: &[SessionMcpServer]) -> ([String; 2], (String, String)) {
    let map: serde_json::Map<String, serde_json::Value> =
        servers.iter().map(|s| (s.name.clone(), s.config())).collect();
    (
        ["-e".to_owned(), crate::detached::PI_MCP_EXTENSION.to_owned()],
        (
            crate::detached::PI_MCP_ENV.to_owned(),
            serde_json::Value::Object(map).to_string(),
        ),
    )
}

/// Everything another client needs to attach; stored as `spec.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSpec {
    pub v: u32,
    pub id: String,
    pub harness: Harness,
    pub cwd: String,
    pub launch: LaunchSpec,
    pub model: Option<String>,
    pub permission: Option<String>,
    /// See [`LaunchRequest::agent`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub resume: Option<String>,
    #[serde(default)]
    pub fork: bool,
    /// The harness's own session id, once known.
    pub native_id: Option<String>,
    /// The harness's name for the session ([`Event::TitleChanged`]), else
    /// the launch title, else the first prompt.
    pub title: Option<String>,
    pub created_ms: u64,
    pub parent: Option<String>,
    /// See [`LaunchRequest::labels`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Kept so relaunches (fork, model change) use it too.
    #[serde(default)]
    pub launcher: Option<Launcher>,
    /// The session's git worktree (see [`LaunchRequest::worktree`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// The sandbox asked for (see [`LaunchRequest::sandbox`]); its rules
    /// for this harness are in `launch.sandbox`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
    /// See [`LaunchRequest::require_sandbox`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_sandbox: bool,
    /// See [`LaunchRequest::deny_instead_of_prompting`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deny_instead_of_prompting: bool,
    /// See [`LaunchRequest::system_prompt`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// See [`LaunchRequest::ask_for_plan`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_for_plan: bool,
    /// See [`LaunchRequest::mcp_servers`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<SessionMcpServer>,
    /// See [`LaunchRequest::spend_cap`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_cap: Option<SpendCap>,
    /// See [`LaunchRequest::checkpoints`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checkpoints: bool,
    /// See [`LaunchRequest::account`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl SessionSpec {
    /// The spec of a session started outside [`Session::launch`] (such as
    /// `acc-ssh`'s), with everything else at its default.
    pub fn new(id: &str, harness: Harness, cwd: &str, launch: LaunchSpec, created_ms: u64) -> Self {
        Self {
            v: SPEC_VERSION,
            id: id.to_owned(),
            harness,
            cwd: cwd.to_owned(),
            launch,
            model: None,
            permission: None,
            agent: None,
            resume: None,
            fork: false,
            native_id: None,
            title: None,
            created_ms,
            parent: None,
            labels: BTreeMap::new(),
            launcher: None,
            worktree: None,
            sandbox: None,
            require_sandbox: false,
            deny_instead_of_prompting: false,
            system_prompt: None,
            ask_for_plan: false,
            mcp_servers: Vec::new(),
            spend_cap: None,
            checkpoints: false,
            account: None,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn from_json(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }

    /// Takes what `event` tells about the session: the harness's session id
    /// and model from [`Event::SessionStarted`] (the model only when none
    /// was chosen), the title from [`Event::TitleChanged`]. Returns `true`
    /// if the spec changed and `spec.json` should be written again, so a
    /// later revive resumes the harness's own session.
    pub fn record(&mut self, event: &Event) -> bool {
        match event {
            Event::SessionStarted { native_id, model, .. } => {
                let mut changed = false;
                if self.native_id.as_deref() != Some(native_id.as_str()) {
                    self.native_id = Some(native_id.clone());
                    changed = true;
                }
                if self.model.is_none() && model.is_some() {
                    self.model.clone_from(model);
                    changed = true;
                }
                changed
            }
            Event::TitleChanged { title } if self.title.as_deref() != Some(title.as_str()) => {
                self.title = Some(title.clone());
                true
            }
            _ => false,
        }
    }
}

/// A request the harness is waiting on the user for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Permission {
    pub request_id: String,
    pub title: String,
    pub options: Vec<PermissionOption>,
    pub kind: BlockKind,
    pub item_id: Option<ItemId>,
    /// The tool call to approve, typed (see [`Event::PermissionRequested`]).
    pub detail: Option<ItemDetail>,
    /// The harness's own tool input or request parameters.
    pub native: Value,
    /// Who the harness says decides it (see [`Event::PermissionRequested`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<Approval>,
    /// The harness says the call only reads (see [`Event::PermissionRequested`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

/// One event with what it changed in the transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Update {
    pub event: Event,
    pub item: Option<ItemChange>,
    /// True while replaying the log of a session being attached: the event
    /// already happened, so clients shouldn't notify about it.
    pub replay: bool,
}

/// What to do for a command.
// Built once per action; boxing a launch request isn't worth the churn.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Outbound {
    /// Write these bytes through [`Session::input_exec`] (may be empty).
    Send(Vec<u8>),
    /// The harness can only do this by starting a new process: launch this
    /// (and stop this session first when `replaces_parent` is set).
    Relaunch(LaunchRequest),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SessionError {
    #[error("invalid session id {0:?}")]
    InvalidId(String),
    #[error("{0:?} needs an absolute working directory, got {1:?}")]
    RelativeCwd(Harness, String),
    #[error("no harness given")]
    NoHarness,
    #[error("invalid worktree name {0:?}")]
    InvalidWorktree(String),
    #[error("invalid account profile name {0:?}")]
    InvalidAccount(String),
    #[error("the session has no worktree")]
    NoWorktree,
    #[error("the session takes no checkpoints")]
    NoCheckpoints,
    #[error("invalid spend cap: the amount must be a number above zero")]
    InvalidSpendCap,
    #[error(
        "invalid MCP server {0:?}: a name of 1-64 of A-Z a-z 0-9 _ - and either a command \
         (with args and env) or an http(s) url (with headers)"
    )]
    InvalidMcpServer(String),
    /// [`LaunchRequest::require_sandbox`] without a [`LaunchRequest::sandbox`].
    #[error("require_sandbox needs a sandbox to require")]
    NoSandbox,
    /// [`Session::revive`] needs the harness's own session id, and this
    /// session stopped before the harness reported one.
    #[error("session {0} can't be recovered: its harness never reported a session id")]
    NotResumable(String),
    /// The snapshot is unreadable, from another version, or of another
    /// session. Attach afresh instead.
    #[error("unusable snapshot: {0}")]
    Snapshot(String),
    #[error(transparent)]
    Driver(#[from] DriverError),
}
