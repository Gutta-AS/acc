//! Detached sessions: a driver bound to a session directory on a host.
//!
//! [`Session`] is what a client holds for one agent. It knows how to start
//! the harness detached ([`crate::detached`]), how to join one that is
//! already running (replaying its log through a fresh driver without
//! re-answering anything), and it folds the driver's events into a
//! [`Transcript`], a [`StateTracker`], usage, quota and open permission
//! requests. Like the rest of the core it does no I/O: it hands out
//! [`Exec`]s to run on the host and takes the bytes they print.
//!
//! A typical client:
//! 1. `Session::launch` (run the returned exec; its stdout is the PID, and
//!    goes to [`Session::on_launched`]), or
//!    `Session::attach` with a spec from [`crate::detached::list_script`]
//!    and then [`Session::status_exec`] → [`Session::on_status`].
//! 2. Follow the log from [`Session::offset`] (with
//!    [`Session::attach_exec`] or a shared [`crate::detached::fan_in_script`])
//!    and pass every chunk to [`Session::feed`].
//! 3. After each `feed` and `command`, write [`Session::take_transmit`]
//!    through [`Session::input_exec`].
//!
//! A client that persists [`Session::snapshot`] can [`Session::restore`]
//! it later (after a relaunch) and read only what the log gained since.

mod driver_setup;
#[cfg(test)]
mod tests;
mod types;

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::acp::launch_spec as acp_launch;
use crate::command::{Apply, Command, CommandEntry, OptionDef, OptionId};
use crate::detached::{SessionDir, Status, parse_log_start, parse_sandbox, parse_status, parse_stderr};
use crate::driver::{Driver, DriverError};
use crate::event::{Approval, ApprovedBy, Event, ItemKind, Quota, Usage};
use crate::exec::Exec;
use crate::harness::{Harness, LaunchSpec};
use crate::policy::{Decision, Policy, Request};
use crate::progress::Progress;
use crate::sandbox::Applied;
use crate::state::{BlockKind, RunState, SessionState, StateSource, StateTracker};
use crate::transcript::{ItemChange, Transcript};
use crate::usage::{Spending, UsageRecord};

pub(crate) use driver_setup::prompt_before_session;
pub use driver_setup::{completions, driver_for, new_session_id, resolve_dir_script};
use driver_setup::{escalation, merge_usage, restore_driver};
pub use types::{
    LaunchRequest, Outbound, Permission, SNAPSHOT_VERSION, SPEC_VERSION, SessionError, SessionMcpServer,
    SessionSpec, SpendCap, SpendUnit, Update,
};
use types::{claude_mcp_json, pi_mcp_launch, takes_http_mcp};

/// After this long without news, a lower-fidelity state source may override.
const STALE_MS: u64 = 30_000;

/// One detached agent session, from one client's point of view.
pub struct Session {
    spec: SessionSpec,
    dir: SessionDir,
    driver: Box<dyn Driver>,
    client_tag: String,
    offset: u64,
    /// While `offset` is below this, fed bytes are a replay of history.
    replay_until: Option<u64>,
    alive: bool,
    tracker: StateTracker,
    transcript: Transcript,
    progress: Progress,
    usage: Usage,
    /// Every [`Usage`] event added up over time, for [`crate::usage::roll_up`].
    spending: Spending,
    quota: Option<Quota>,
    quota_at_ms: Option<u64>,
    permissions: Vec<Permission>,
    /// Rules this client answers approvals with (see [`Session::set_policy`]).
    policy: Option<Policy>,
    /// Requests the policy already answered, so a failed answer isn't retried.
    policed: Vec<String>,
    transmit: Vec<u8>,
    /// First prompt, held until the harness has a session to take it.
    pending_prompt: Option<Command>,
    spec_dirty: bool,
    exited: bool,
    /// The harness has been sent its handshake (or the attach queries)
    /// by this client. They aren't repeated on a reconnect or a restore:
    /// every query's answer lands in the log, which would grow per attach.
    handshaken: bool,
    /// What the host's sandbox applied, once a launch or status said.
    sandbox: Option<Applied>,
    /// When the log last grew, for [`Session::tick`]. Not kept in a
    /// snapshot: a restored session waits for new output first.
    last_output_ms: Option<u64>,
    /// The next write carries a prompt: [`Session::input_exec`] takes a
    /// checkpoint before it.
    prompt_due: AtomicBool,
}

/// What [`Session::snapshot`] writes; borrowed on the way out.
#[derive(Serialize, Deserialize)]
struct Snapshot<'a> {
    v: u32,
    spec: Cow<'a, SessionSpec>,
    client_tag: Cow<'a, str>,
    driver: Value,
    offset: u64,
    tracker: Cow<'a, StateTracker>,
    transcript: Cow<'a, Transcript>,
    progress: Cow<'a, Progress>,
    usage: Cow<'a, Usage>,
    #[serde(default)]
    spending: Option<Cow<'a, Spending>>,
    quota: Cow<'a, Option<Quota>>,
    #[serde(default)]
    quota_at_ms: Option<u64>,
    permissions: Cow<'a, [Permission]>,
    pending_prompt: Cow<'a, Option<Command>>,
    spec_dirty: bool,
    exited: bool,
    handshaken: bool,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.spec.id)
            .field("harness", &self.spec.harness)
            .field("offset", &self.offset)
            .field("replay_until", &self.replay_until)
            .field("items", &self.transcript.len())
            .finish_non_exhaustive()
    }
}

/// Separates the status line from the history in [`Session::status_exec`].
const HISTORY_MARK: &str = "--acc-history--";

impl Session {
    /// Starts a new detached session. Run the returned exec on the host
    /// (its stdout is the harness PID), pass its output to
    /// [`Session::on_launched`], then follow the log from [`Session::offset`].
    pub fn launch(
        req: LaunchRequest,
        id: &str,
        client_tag: &str,
        now_ms: u64,
    ) -> Result<(Self, Exec), SessionError> {
        let dir = SessionDir::new(id).ok_or_else(|| SessionError::InvalidId(id.to_owned()))?;
        let harness = req.harness.ok_or(SessionError::NoHarness)?;
        if harness.native_acp() && !req.cwd.starts_with('/') {
            return Err(SessionError::RelativeCwd(harness, req.cwd));
        }
        if let Some(name) = req
            .worktree
            .as_deref()
            .filter(|n| !crate::worktree::valid_name(n))
        {
            return Err(SessionError::InvalidWorktree(name.to_owned()));
        }
        // The profile's directory and the variable that selects it.
        let profile = match req.account.as_deref() {
            None => None,
            Some(name) if !crate::harness::valid_profile_name(name) => {
                return Err(SessionError::InvalidAccount(name.to_owned()));
            }
            Some(name) => {
                let (Some(var), Some(dir)) = (
                    harness.config_dir_env(),
                    crate::harness::profile_dir(harness, name),
                ) else {
                    return Err(SessionError::Driver(DriverError::Unsupported {
                        harness,
                        what: "account profiles",
                    }));
                };
                Some((var, dir))
            }
        };
        if let Some(bad) = req.mcp_servers.iter().find(|s| !s.valid()) {
            return Err(SessionError::InvalidMcpServer(bad.name.clone()));
        }
        if req.mcp_servers.iter().any(SessionMcpServer::is_http) && !takes_http_mcp(harness) {
            return Err(SessionError::Driver(DriverError::Unsupported {
                harness,
                what: "session MCP servers over HTTP (give it a stdio server)",
            }));
        }
        if req.require_sandbox && req.sandbox.is_none() {
            return Err(SessionError::NoSandbox);
        }
        if let Some(cap) = &req.spend_cap {
            if !(cap.amount.is_finite() && cap.amount > 0.0) {
                return Err(SessionError::InvalidSpendCap);
            }
            if cap.flag(harness).is_none() {
                return Err(SessionError::Driver(DriverError::Unsupported {
                    harness,
                    what: "a spend cap in this unit (Claude counts USD, Copilot AI credits, the rest have none)",
                }));
            }
        }
        let mut spec = SessionSpec {
            v: SPEC_VERSION,
            id: id.to_owned(),
            harness,
            cwd: req.cwd.clone(),
            launch: LaunchSpec {
                program: String::new(),
                args: Vec::new(),
                env: Vec::new(),
                protocol: harness.preferred_protocol(),
                sandbox: None,
            },
            model: req.model.clone(),
            permission: req.permission.clone(),
            agent: req.agent.clone(),
            resume: req.resume.clone(),
            fork: req.fork,
            native_id: if req.fork { None } else { req.resume.clone() },
            title: req.title.clone(),
            created_ms: now_ms,
            parent: req.parent.clone(),
            labels: req.labels.clone(),
            launcher: req.launcher.clone(),
            worktree: req.worktree.clone(),
            sandbox: req.sandbox.clone(),
            require_sandbox: req.require_sandbox,
            deny_instead_of_prompting: req.deny_instead_of_prompting,
            system_prompt: req.system_prompt.clone().filter(|p| !p.trim().is_empty()),
            ask_for_plan: req.ask_for_plan,
            mcp_servers: req.mcp_servers.clone(),
            spend_cap: req.spend_cap,
            checkpoints: req.checkpoints,
            account: req.account.clone(),
        };
        let mut driver = driver_for(&spec, false, client_tag);
        spec.launch = match harness {
            h if h.native_acp() => acp_launch(
                h,
                spec.model.as_deref(),
                spec.permission.as_deref(),
                spec.agent.as_deref(),
            ),
            Harness::Codex => Harness::Codex.launch(None),
            _ => driver.launch(spec.resume.as_deref()),
        };
        // Claude and pi take it on the command line (the others get it in
        // their protocol, see `driver_for`). pi has no to-do tool to ask for.
        let ask = harness == Harness::Claude && spec.ask_for_plan;
        let prompt = crate::progress::with_ask_for_plan(spec.system_prompt.as_deref(), ask);
        if let (Harness::Claude | Harness::Pi, Some(prompt)) = (harness, prompt) {
            spec.launch
                .args
                .extend(["--append-system-prompt".to_owned(), prompt]);
        }
        if ask {
            spec.launch
                .args
                .push(format!("--allowedTools={}", crate::progress::CLAUDE_TASK_TOOLS));
        }
        // A file in the session directory, written from the launch's stdin,
        // so neither headers nor env values show on a command line.
        let mcp_json = (harness == Harness::Claude && !spec.mcp_servers.is_empty()).then(|| {
            spec.launch
                .args
                .push(format!("--mcp-config={}", dir.mcp_config_path()));
            claude_mcp_json(&spec.mcp_servers)
        });
        if harness == Harness::Pi && !spec.mcp_servers.is_empty() {
            let (args, env) = pi_mcp_launch(&spec.mcp_servers);
            spec.launch.args.extend(args);
            spec.launch.env.push(env);
        }
        if let Some(flag) = spec.spend_cap.and_then(|c| c.flag(harness)) {
            spec.launch.args.push(flag);
        }
        if let (Harness::Claude, true, Some(_)) = (harness, req.allow_account_switch, &spec.resume) {
            spec.launch.args.push("--allow-account-switch".to_owned());
        }
        if let Some((var, dir)) = &profile {
            spec.launch.env.push(((*var).to_owned(), dir.clone()));
        }
        if let Some(launcher) = &spec.launcher {
            spec.launch = launcher.wrap(spec.launch);
        }
        // Outermost, so a launcher's prefix (`nice`, `env`) runs inside it.
        spec.launch.sandbox = spec.sandbox.as_ref().map(|s| {
            let mut rules = crate::sandbox::Rules {
                required: spec.require_sandbox,
                ..crate::sandbox::rules(harness, s)
            };
            // The profile holds the login the harness refreshes.
            if let Some((_, dir)) = &profile {
                rules.write.push(dir.clone());
            }
            rules
        });
        let mut exec = dir.launch_exec(
            &spec.launch,
            &spec.cwd,
            Some(&spec.to_json()),
            mcp_json.as_deref(),
        );
        if spec.checkpoints {
            exec.script
                .push_str(&crate::checkpoint::follower_script(&dir, &spec.cwd, harness));
        }
        let mut transmit = driver.handshake();
        let has_text = req.prompt.as_deref().is_some_and(|p| !p.trim().is_empty());
        let mut pending_prompt = (has_text || !req.attachments.is_empty()).then(|| Command::Prompt {
            text: req.prompt.unwrap_or_default(),
            attachments: req.attachments,
            synthetic: false,
        });
        if harness == Harness::Pi
            && let Some(model) = &spec.model
        {
            transmit.extend(driver.command(Command::SetOption {
                id: OptionId::Model,
                value: model.clone(),
            })?);
        }
        let mut prompt_due = false;
        if prompt_before_session(harness)
            && let Some(prompt) = pending_prompt.take()
        {
            prompt_due = true;
            transmit.extend(driver.command(prompt)?);
        }
        let session = Self {
            dir,
            driver,
            client_tag: client_tag.to_owned(),
            offset: 0,
            replay_until: Some(0),
            alive: true,
            tracker: StateTracker::new(STALE_MS),
            transcript: Transcript::new(),
            progress: Progress::new(),
            usage: Usage::default(),
            spending: Spending::new(harness),
            quota: None,
            quota_at_ms: None,
            permissions: Vec::new(),
            policy: None,
            policed: Vec::new(),
            transmit,
            pending_prompt,
            spec_dirty: false,
            exited: false,
            handshaken: true,
            sandbox: None,
            last_output_ms: None,
            prompt_due: AtomicBool::new(prompt_due),
            spec,
        };
        Ok((session, exec))
    }

    /// Starts the harness of a session that is no longer running (its host
    /// rebooted, or it exited) again under the same id, resuming the
    /// harness's own session ([`SessionSpec::native_id`]) with the stored
    /// model, permission, launcher, worktree, sandbox, title and labels.
    /// Fails with [`SessionError::NotResumable`] when there is no native id.
    ///
    /// Check first that the session isn't running (`spec` from
    /// [`crate::detached::list_script`], or [`Session::status_exec`]); the
    /// launch exec also fails with [`crate::detached::EXIT_RUNNING`] if it
    /// is. Continue as after [`Session::launch`]: the new run's output is
    /// appended to the same log, and [`Session::on_launched`] moves
    /// [`Session::offset`] past what the earlier run wrote. Other clients
    /// keep their offsets and read on.
    pub fn revive(spec: &SessionSpec, client_tag: &str) -> Result<(Self, Exec), SessionError> {
        let native_id = spec
            .native_id
            .clone()
            .ok_or_else(|| SessionError::NotResumable(spec.id.clone()))?;
        let req = LaunchRequest {
            harness: Some(spec.harness),
            cwd: spec.cwd.clone(),
            model: spec.model.clone(),
            permission: spec.permission.clone(),
            agent: spec.agent.clone(),
            resume: Some(native_id),
            fork: false,
            title: spec.title.clone(),
            prompt: None,
            attachments: Vec::new(),
            parent: spec.parent.clone(),
            replaces_parent: false,
            labels: spec.labels.clone(),
            launcher: spec.launcher.clone(),
            worktree: spec.worktree.clone(),
            sandbox: spec.sandbox.clone(),
            require_sandbox: spec.require_sandbox,
            deny_instead_of_prompting: spec.deny_instead_of_prompting,
            system_prompt: spec.system_prompt.clone(),
            ask_for_plan: spec.ask_for_plan,
            mcp_servers: spec.mcp_servers.clone(),
            spend_cap: spec.spend_cap,
            checkpoints: spec.checkpoints,
            account: spec.account.clone(),
            allow_account_switch: false,
        };
        // The same session: snapshots taken before still match it.
        Self::launch(req, &spec.id, client_tag, spec.created_ms)
    }

    /// Joins a session started earlier (by this client or another). Run
    /// [`Session::status_exec`] and pass its output to
    /// [`Session::on_status`] before following the log.
    pub fn attach(spec: SessionSpec, client_tag: &str) -> Result<Self, SessionError> {
        let dir = SessionDir::new(&spec.id).ok_or_else(|| SessionError::InvalidId(spec.id.clone()))?;
        let driver = driver_for(&spec, true, client_tag);
        Ok(Self {
            dir,
            driver,
            client_tag: client_tag.to_owned(),
            offset: 0,
            replay_until: None,
            alive: false,
            tracker: StateTracker::new(STALE_MS),
            transcript: Transcript::new(),
            progress: Progress::new(),
            usage: Usage::default(),
            spending: Spending::new(spec.harness),
            quota: None,
            quota_at_ms: None,
            permissions: Vec::new(),
            policy: None,
            policed: Vec::new(),
            transmit: Vec::new(),
            pending_prompt: None,
            spec_dirty: false,
            exited: false,
            handshaken: false,
            sandbox: None,
            last_output_ms: None,
            prompt_due: AtomicBool::new(false),
            spec,
        })
    }

    /// Everything this client has read of the session, as JSON, for
    /// [`Session::restore`]. `None` if a driver can't be saved.
    pub fn snapshot(&self) -> Option<String> {
        let snap = Snapshot {
            v: SNAPSHOT_VERSION,
            spec: Cow::Borrowed(&self.spec),
            client_tag: Cow::Borrowed(&self.client_tag),
            driver: self.driver.snapshot()?,
            offset: self.offset,
            tracker: Cow::Borrowed(&self.tracker),
            transcript: Cow::Borrowed(&self.transcript),
            progress: Cow::Borrowed(&self.progress),
            usage: Cow::Borrowed(&self.usage),
            spending: Some(Cow::Borrowed(&self.spending)),
            quota: Cow::Borrowed(&self.quota),
            quota_at_ms: self.quota_at_ms,
            permissions: Cow::Borrowed(&self.permissions),
            pending_prompt: Cow::Borrowed(&self.pending_prompt),
            spec_dirty: self.spec_dirty,
            exited: self.exited,
            handshaken: self.handshaken,
        };
        serde_json::to_string(&snap).ok()
    }

    /// Picks a session up from a [`Session::snapshot`], for the session
    /// `spec` describes (as listed on the host now). Continue as after
    /// [`Session::attach`]: [`Session::on_status`], then follow the log from
    /// [`Session::offset`]. What the log gained since the snapshot replays
    /// like history. If the log turns out shorter than the snapshot read
    /// (it was replaced), `on_status` starts over from offset 0.
    pub fn restore(snapshot: &str, spec: SessionSpec) -> Result<Self, SessionError> {
        let bad = |why: &str| SessionError::Snapshot(why.to_owned());
        let snap: Snapshot<'static> = serde_json::from_str(snapshot).map_err(|e| bad(&e.to_string()))?;
        if snap.v != SNAPSHOT_VERSION {
            return Err(bad(&format!("version {}", snap.v)));
        }
        let saved = snap.spec.into_owned();
        if saved.id != spec.id || saved.harness != spec.harness || saved.created_ms != spec.created_ms {
            return Err(bad("another session"));
        }
        let dir = SessionDir::new(&spec.id).ok_or_else(|| SessionError::InvalidId(spec.id.clone()))?;
        let driver = restore_driver(spec.harness, snap.driver).map_err(|e| bad(&e.to_string()))?;
        // The host's spec may be newer (another client named the session);
        // what only this client learned is kept.
        let mut spec = spec;
        if spec.native_id.is_none() {
            spec.native_id = saved.native_id;
        }
        if spec.title.is_none() {
            spec.title = saved.title;
        }
        if spec.model.is_none() {
            spec.model = saved.model;
        }
        Ok(Self {
            dir,
            driver,
            client_tag: snap.client_tag.into_owned(),
            offset: snap.offset,
            replay_until: None,
            alive: false,
            tracker: snap.tracker.into_owned(),
            transcript: snap.transcript.into_owned(),
            progress: snap.progress.into_owned(),
            usage: snap.usage.into_owned(),
            spending: snap
                .spending
                .map_or_else(|| Spending::new(spec.harness), Cow::into_owned),
            quota: snap.quota.into_owned(),
            quota_at_ms: snap.quota_at_ms,
            permissions: snap.permissions.into_owned(),
            policy: None,
            policed: Vec::new(),
            transmit: Vec::new(),
            pending_prompt: snap.pending_prompt.into_owned(),
            spec_dirty: snap.spec_dirty,
            exited: snap.exited,
            handshaken: snap.handshaken,
            sandbox: None,
            last_output_ms: None,
            prompt_due: AtomicBool::new(false),
            spec,
        })
    }

    // ---- execs -------------------------------------------------------------

    /// Checks the session and, for harnesses that keep history their
    /// protocol won't replay, reads it, so pass the output to
    /// [`Session::on_status`] before feeding the log.
    pub fn status_exec(&self) -> Exec {
        let history = self
            .spec
            .native_id
            .as_deref()
            .and_then(|id| self.driver.history_script(id));
        match history {
            Some(h) => Exec::new(format!("{}echo {HISTORY_MARK}\n{h}", self.dir.status_script())),
            None => Exec::new(self.dir.status_script()),
        }
    }

    /// Follows the log from the current offset, for clients that use one
    /// channel per session rather than a shared fan-in.
    pub fn attach_exec(&self) -> Exec {
        Exec::new(self.dir.attach_script(self.offset))
    }

    /// Writes `bytes` to the harness (typically [`Session::take_transmit`]).
    /// With checkpoints on, the first write after a prompt command snapshots
    /// the working tree before it writes.
    pub fn input_exec(&self, bytes: Vec<u8>) -> Exec {
        let script = self.dir.input_script();
        if self.spec.checkpoints && !bytes.is_empty() && self.prompt_due.swap(false, Ordering::Relaxed) {
            let start = crate::checkpoint::create_script(
                &self.dir,
                &self.spec.cwd,
                crate::checkpoint::CheckpointKind::Start,
            );
            return Exec::with_stdin(format!("{start}{script}"), bytes);
        }
        Exec::with_stdin(script, bytes)
    }

    /// Prints the session's checkpoints; parse them with
    /// [`crate::checkpoint::parse_checkpoints`].
    pub fn checkpoint_list_exec(&self) -> Result<Exec, SessionError> {
        self.checkpoints()?;
        Ok(Exec::new(crate::checkpoint::list_script(&self.dir)))
    }

    /// Prints what changed from checkpoint `from` to `to` (to the files as
    /// they are now when `None`) as a `git diff`.
    pub fn checkpoint_diff_exec(&self, from: u32, to: Option<u32>) -> Result<Exec, SessionError> {
        self.checkpoints()?;
        Ok(Exec::new(crate::checkpoint::diff_script(
            &self.dir,
            &self.spec.cwd,
            from,
            to,
        )))
    }

    /// Puts the files back to checkpoint `seq`; parse the output with
    /// [`crate::checkpoint::parse_restore`]. Only while no turn runs.
    pub fn checkpoint_restore_exec(&self, seq: u32) -> Result<Exec, SessionError> {
        self.checkpoints()?;
        Ok(Exec::new(crate::checkpoint::restore_script(
            &self.dir,
            &self.spec.cwd,
            seq,
        )))
    }

    /// Keeps the last `keep` checkpoints (0 removes them all).
    pub fn checkpoint_prune_exec(&self, keep: u32) -> Result<Exec, SessionError> {
        self.checkpoints()?;
        Ok(Exec::new(crate::checkpoint::prune_script(
            &self.dir,
            &self.spec.cwd,
            keep,
        )))
    }

    fn checkpoints(&self) -> Result<(), SessionError> {
        if self.spec.checkpoints {
            Ok(())
        } else {
            Err(SessionError::NoCheckpoints)
        }
    }

    /// [`Session::kill_exec`]'s script, with the checkpoints removed too
    /// (while the working tree is still there to find them from).
    fn kill_and_prune(&self) -> String {
        let kill = self.dir.kill_script(2_000);
        if !self.spec.checkpoints {
            return kill;
        }
        format!(
            "{}{kill}{}",
            crate::checkpoint::unfollow_script(&self.dir),
            crate::checkpoint::prune_script(&self.dir, &self.spec.cwd, 0)
        )
    }

    /// Starts a follower on the host that records approvals, finished turns,
    /// errors and the exit in `events.ndjson` while no client is connected,
    /// and runs `hook` for each (see [`crate::watch`]). Run it again after a
    /// relaunch; running it again replaces the hook.
    pub fn watch_exec(&self, hook: Option<&crate::watch::Hook>) -> Exec {
        Exec::new(crate::watch::watch_script(&self.dir, self.spec.harness, hook))
    }

    /// Prints the follower's events from byte `offset`; parse them with
    /// [`crate::watch::parse_events`].
    pub fn events_exec(&self, offset: u64) -> Exec {
        Exec::new(crate::watch::events_script(&self.dir, offset))
    }

    pub fn kill_exec(&self) -> Exec {
        Exec::new(self.dir.kill_script(3_000))
    }

    /// Stops the harness if it still runs, then deletes the session.
    pub fn remove_exec(&self) -> Exec {
        Exec::new(format!("{}{}", self.kill_and_prune(), self.dir.remove_script()))
    }

    /// Prints what the session changed in its worktree as a `git diff`;
    /// parse it with [`crate::item::parse_unified`].
    pub fn worktree_diff_exec(&self) -> Result<Exec, SessionError> {
        Ok(Exec::new(crate::worktree::diff_script(self.worktree()?)))
    }

    /// Commits the worktree's changes and merges them into the branch
    /// checked out in the repository (one squashed commit with `squash`).
    /// Exits [`crate::worktree::EXIT_CONFLICT`] when they conflict.
    pub fn worktree_merge_exec(&self, message: &str, squash: bool) -> Result<Exec, SessionError> {
        Ok(Exec::new(crate::worktree::merge_script(
            self.worktree()?,
            message,
            squash,
        )))
    }

    /// Stops the harness, then deletes the worktree and its branch.
    pub fn worktree_discard_exec(&self) -> Result<Exec, SessionError> {
        Ok(Exec::new(format!(
            "{}{}",
            self.kill_and_prune(),
            crate::worktree::discard_script(self.worktree()?)
        )))
    }

    fn worktree(&self) -> Result<&str, SessionError> {
        self.spec.worktree.as_deref().ok_or(SessionError::NoWorktree)
    }

    /// `spec.json` needs rewriting (the native id or title became known).
    /// Returns the exec once; run it when convenient.
    pub fn take_spec_write(&mut self) -> Option<Exec> {
        if !std::mem::take(&mut self.spec_dirty) {
            return None;
        }
        Some(self.dir.write_spec_exec(&self.spec.to_json()))
    }

    // ---- input ---------------------------------------------------------------

    /// Applies the output of [`Session::status_exec`].
    pub fn on_status(&mut self, stdout: &str, now_ms: u64) -> Vec<Update> {
        let (stdout, history) = match stdout.split_once(&format!("\n{HISTORY_MARK}\n")) {
            Some((status, history)) => (status, Some(history)),
            None => (stdout, None),
        };
        let status = parse_status(stdout);
        if let Some(status) = &status
            && !matches!(status, Status::Missing)
            && status.size() < self.offset
        {
            // Not the log this client read (restored from an old snapshot).
            self.start_over();
        }
        if let Some(history) = history {
            self.driver.on_history(history);
        }
        let mut out = Vec::new();
        self.on_sandbox(stdout, &mut out);
        let Some(status) = status else {
            return out;
        };
        if self.replay_until.is_none() {
            self.replay_until = Some(status.size());
        }
        match status {
            Status::Alive { .. } => {
                self.alive = true;
                if self.offset >= self.replay_until.unwrap_or(0) {
                    self.finish_replay();
                }
            }
            Status::Exited { code, .. } => self.exit(code, parse_stderr(stdout), now_ms, &mut out),
            Status::Interrupted { .. } | Status::Missing => self.exit(None, None, now_ms, &mut out),
        }
        self.police(&mut out);
        out
    }

    /// Applies the output of the launch exec (the PID, where this run's
    /// output starts in the log, then for a sandboxed session what the host
    /// applied). Follow the log from [`Session::offset`] afterwards: past
    /// an earlier run's output when the session was relaunched
    /// ([`Session::revive`]). A session that asked for a sandbox but runs
    /// unconfined gets an [`Event::Notice`].
    pub fn on_launched(&mut self, stdout: &str) -> Vec<Update> {
        let mut out = Vec::new();
        if let Some(start) = parse_log_start(stdout)
            && self.offset == 0
        {
            // An earlier run's output belongs to its own process; this
            // driver's requests would match its replies.
            self.offset = start;
            self.replay_until = Some(start);
        }
        self.on_sandbox(stdout, &mut out);
        out
    }

    /// What the host's sandbox applied: `None` until a launch or status
    /// output said, and for sessions that didn't ask for one.
    pub fn sandbox(&self) -> Option<&Applied> {
        self.sandbox.as_ref()
    }

    /// Records the sandbox line of a launch or status output, with a notice
    /// the first time it says the harness runs unconfined.
    fn on_sandbox(&mut self, stdout: &str, out: &mut Vec<Update>) {
        let Some(applied) = parse_sandbox(stdout) else {
            return;
        };
        if self.sandbox.is_none()
            && let Some(message) = applied.notice()
        {
            out.push(Update {
                event: Event::Notice { message },
                item: None,
                replay: false,
            });
        }
        self.sandbox = Some(applied);
    }

    /// Applies the content of the session's exit file (from a fan-in entry).
    pub fn on_exit_file(&mut self, text: &str, now_ms: u64) -> Vec<Update> {
        let mut out = Vec::new();
        self.exit(text.trim().parse().ok(), None, now_ms, &mut out);
        out
    }

    /// Feeds bytes from the log, which must start at [`Session::offset`].
    pub fn feed(&mut self, bytes: &[u8], now_ms: u64) -> Vec<Update> {
        let mut out = self.take_updates(now_ms);
        if !bytes.is_empty() {
            self.last_output_ms = Some(now_ms);
        }
        let until = self.replay_until.unwrap_or(u64::MAX);
        let split = if self.offset < until {
            (until - self.offset).min(bytes.len() as u64) as usize
        } else {
            0
        };
        let (old, new) = bytes.split_at(split);
        if !old.is_empty() {
            self.read_log(old, true, now_ms, &mut out);
            // Replies to requests that were answered long ago must not be sent again.
            let _ = self.driver.poll_transmit();
            if self.offset >= until && self.replay_until.is_some() {
                self.finish_replay();
            }
        }
        if !new.is_empty() {
            self.read_log(new, false, now_ms, &mut out);
            let t = self.driver.poll_transmit();
            self.transmit.extend(t);
        }
        out.extend(self.take_updates(now_ms));
        self.police(&mut out);
        out
    }

    /// Hands the driver log bytes line by line, so every item knows where in
    /// the log it began.
    fn read_log(&mut self, bytes: &[u8], replay: bool, now_ms: u64, out: &mut Vec<Update>) {
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            self.offset += line.len() as u64;
            let events = self.driver.on_output(line);
            self.transcript.set_log_offset(Some(self.offset));
            self.apply(events, replay, now_ms, out);
        }
        self.transcript.set_log_offset(None);
    }

    /// When to call [`Session::tick`] next (milliseconds since the Unix
    /// epoch): the driver waits for the harness to fall silent, such as to
    /// end a turn background work woke without a prompt. `None` while
    /// nothing waits; ask again after every [`Session::feed`] and
    /// [`Session::command`].
    pub fn next_tick_ms(&self) -> Option<u64> {
        if self.exited || self.replay_until.is_none_or(|until| self.offset < until) {
            return None;
        }
        let quiet = self.driver.quiet_after_ms()?;
        Some(self.last_output_ms?.saturating_add(quiet))
    }

    /// Lets the session act on the time: once the log has been silent long
    /// enough (see [`Session::next_tick_ms`]), returns what that silence
    /// means, such as the woken turn completing. Cheap; calling it early or
    /// when nothing waits returns nothing.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Update> {
        let mut out = Vec::new();
        if self.next_tick_ms().is_none_or(|at| now_ms < at) {
            return out;
        }
        let events = self.driver.on_quiet();
        self.apply(events, false, now_ms, &mut out);
        self.police(&mut out);
        out
    }

    /// What the last command did that the harness won't report, such as the
    /// prompt of a harness that doesn't repeat it. Call after
    /// [`Session::command`] to show it at once; otherwise the next
    /// [`Session::feed`] returns it.
    pub fn take_updates(&mut self, now_ms: u64) -> Vec<Update> {
        let mut out = Vec::new();
        let events = self.driver.take_events();
        // A prompt just sent shows before the log echoes it.
        self.transcript
            .set_log_offset((!self.is_replaying()).then_some(self.offset));
        self.apply(events, false, now_ms, &mut out);
        self.transcript.set_log_offset(None);
        out
    }

    /// Turns a command into bytes for the harness, or a relaunch.
    pub fn command(&mut self, cmd: Command) -> Result<Outbound, SessionError> {
        match &cmd {
            Command::Fork if self.spec.harness == Harness::Claude => {
                return Ok(Outbound::Relaunch(self.relaunch(true, None)));
            }
            Command::Handoff { harness, prompt } => {
                return Ok(Outbound::Relaunch(self.handoff(*harness, prompt.as_deref())?));
            }
            Command::SwitchAccount { account } => {
                return Ok(Outbound::Relaunch(self.switch_account(account.clone())?));
            }
            Command::SetOption { id, value } => {
                let restart = self
                    .driver
                    .options()
                    .iter()
                    .any(|o| o.id == *id && o.apply == Apply::Restart);
                // Options the harness only takes at spawn (Cursor's model,
                // Cursor and opencode permissions) mean a relaunch.
                if restart && matches!(id, OptionId::Model | OptionId::Permission) {
                    return Ok(Outbound::Relaunch(
                        self.relaunch(false, Some((*id, value.clone()))),
                    ));
                }
            }
            Command::AnswerPermission { request_id, .. } => {
                let request_id = request_id.clone();
                let bytes = self.driver.command(cmd)?;
                self.permissions.retain(|p| p.request_id != request_id);
                return Ok(Outbound::Send(bytes));
            }
            _ => {}
        }
        let prompt = matches!(cmd, Command::Prompt { .. });
        let bytes = self.driver.command(cmd)?;
        if prompt {
            self.prompt_due.store(true, Ordering::Relaxed);
        }
        Ok(Outbound::Send(bytes))
    }

    /// A relaunch of this session, with `set` (a model or permission)
    /// replacing what it was launched with.
    fn relaunch(&self, fork: bool, set: Option<(OptionId, String)>) -> LaunchRequest {
        let (mut model, mut permission) = (None, None);
        match set {
            Some((OptionId::Model, v)) => model = Some(v),
            Some((OptionId::Permission, v)) => permission = Some(v),
            _ => {}
        }
        LaunchRequest {
            harness: Some(self.spec.harness),
            cwd: self.spec.cwd.clone(),
            model: model.or_else(|| self.spec.model.clone()),
            permission: permission.or_else(|| self.spec.permission.clone()),
            agent: self.spec.agent.clone(),
            resume: self.spec.native_id.clone().or_else(|| self.spec.resume.clone()),
            fork,
            title: self.spec.title.clone(),
            prompt: None,
            attachments: Vec::new(),
            parent: Some(self.spec.id.clone()),
            replaces_parent: !fork,
            labels: self.spec.labels.clone(),
            launcher: self.spec.launcher.clone(),
            worktree: self.spec.worktree.clone(),
            sandbox: self.spec.sandbox.clone(),
            require_sandbox: self.spec.require_sandbox,
            deny_instead_of_prompting: self.spec.deny_instead_of_prompting,
            system_prompt: self.spec.system_prompt.clone(),
            ask_for_plan: self.spec.ask_for_plan,
            mcp_servers: self.spec.mcp_servers.clone(),
            spend_cap: self.spec.spend_cap,
            checkpoints: self.spec.checkpoints,
            account: self.spec.account.clone(),
            allow_account_switch: false,
        }
    }

    /// A new session of the same harness, model and settings on the same
    /// directory (and worktree), whose first prompt is this conversation so
    /// far followed by `next`. For a session that can't be resumed, such as
    /// after a [`Session::revive`] whose harness reports
    /// [`DriverError::SessionNotFound`] (see [`Session::failure`]). Call it
    /// on the session that holds the conversation: the revived one starts
    /// reading after the earlier run, so ask the session that followed that
    /// run (or was restored from its snapshot). `replaces_parent` is set:
    /// stop the revived run before launching.
    pub fn fresh_start(&self, next: Option<&str>) -> LaunchRequest {
        let prompt = crate::handoff::primer(
            &self.transcript,
            self.spec.harness,
            &self.spec.cwd,
            next,
            crate::handoff::PRIMER_CHARS,
        );
        LaunchRequest {
            resume: None,
            prompt: Some(prompt),
            ..self.relaunch(false, None)
        }
    }

    /// A new session of `to` on the same directory (and worktree), whose
    /// first prompt is this conversation so far followed by `next`. This
    /// session keeps running; stop it if it should end.
    fn handoff(&self, to: Harness, next: Option<&str>) -> Result<LaunchRequest, SessionError> {
        if to == self.spec.harness {
            return Err(SessionError::Driver(DriverError::Unsupported {
                harness: to,
                what: "a handoff to the same harness (fork instead)",
            }));
        }
        let prompt = crate::handoff::primer(
            &self.transcript,
            self.spec.harness,
            &self.spec.cwd,
            next,
            crate::handoff::PRIMER_CHARS,
        );
        Ok(LaunchRequest {
            harness: Some(to),
            cwd: self.spec.cwd.clone(),
            title: self.spec.title.clone(),
            prompt: Some(prompt),
            parent: Some(self.spec.id.clone()),
            worktree: self.spec.worktree.clone(),
            // Same wrapper and confinement; `launch` resolves the sandbox's
            // rules for the new harness.
            launcher: self.spec.launcher.clone(),
            sandbox: self.spec.sandbox.clone(),
            require_sandbox: self.spec.require_sandbox,
            system_prompt: self.spec.system_prompt.clone(),
            ask_for_plan: self.spec.ask_for_plan,
            mcp_servers: self.spec.mcp_servers.clone(),
            // Unless the new harness doesn't count in that unit.
            spend_cap: self.spec.spend_cap.filter(|c| c.flag(to).is_some()),
            checkpoints: self.spec.checkpoints,
            ..LaunchRequest::default()
        })
    }

    /// The same conversation under another account profile (`None`: the
    /// default login), replacing this session. Claude, Codex and pi resume
    /// their own session there, since a profile shares the default home's
    /// sessions (`acc-accounts` links them in); Claude is told to allow the
    /// account switch. The ACP agents keep sessions per config directory
    /// as far as is known, so they start a new session primed with the
    /// conversation so far (see [`crate::handoff`]).
    fn switch_account(&self, account: Option<String>) -> Result<LaunchRequest, SessionError> {
        let harness = self.spec.harness;
        if harness.config_dir_env().is_none() {
            return Err(SessionError::Driver(DriverError::Unsupported {
                harness,
                what: "account profiles",
            }));
        }
        if let Some(name) = account
            .as_deref()
            .filter(|n| !crate::harness::valid_profile_name(n))
        {
            return Err(SessionError::InvalidAccount(name.to_owned()));
        }
        if harness.native_acp() {
            let prompt = crate::handoff::primer(
                &self.transcript,
                harness,
                &self.spec.cwd,
                None,
                crate::handoff::PRIMER_CHARS,
            );
            return Ok(LaunchRequest {
                resume: None,
                prompt: Some(prompt),
                account,
                ..self.relaunch(false, None)
            });
        }
        Ok(LaunchRequest {
            account,
            allow_account_switch: harness == Harness::Claude,
            ..self.relaunch(false, None)
        })
    }

    /// Bytes the session wants written to the harness.
    pub fn take_transmit(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.transmit)
    }

    // ---- state ---------------------------------------------------------------

    pub fn spec(&self) -> &SessionSpec {
        &self.spec
    }

    pub fn id(&self) -> &str {
        &self.spec.id
    }

    pub fn harness(&self) -> Harness {
        self.spec.harness
    }

    /// Bytes of the log consumed so far; follow the log from here.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Why the session can't go on, when retrying won't help:
    /// [`DriverError::SessionNotFound`] when the harness doesn't have the
    /// session that [`Session::revive`] (or a launch with `resume`) asked
    /// for, or answers a prompt or option change as if it had lost it. The
    /// state is [`RunState::Error`] by then; start afresh with
    /// [`Session::fresh_start`].
    pub fn failure(&self) -> Option<DriverError> {
        self.driver.failure()
    }

    pub fn is_replaying(&self) -> bool {
        self.replay_until.is_none_or(|u| self.offset < u)
    }

    pub fn is_alive(&self) -> bool {
        self.alive && !self.exited
    }

    pub fn state(&self) -> Option<&SessionState> {
        self.tracker.current()
    }

    pub fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    /// Where the agent is in its work: its plans, goal and activity.
    pub fn progress(&self) -> &Progress {
        &self.progress
    }

    pub fn usage(&self) -> &Usage {
        &self.usage
    }

    pub fn quota(&self) -> Option<&Quota> {
        self.quota.as_ref()
    }

    /// What the session spent over time and the quota it last reported, to
    /// add up across sessions with [`crate::usage::roll_up`]. Usage replayed
    /// from the log on attach is dated to the session's start, since the log
    /// has no times; usage read live is dated by the caller's clock.
    pub fn usage_record(&self) -> UsageRecord {
        UsageRecord {
            session_id: self.spec.id.clone(),
            harness: self.spec.harness,
            buckets: self.spending.buckets(),
            quota: self.quota.clone(),
            quota_at_ms: self.quota_at_ms,
            profile: self.spec.account.clone(),
        }
    }

    pub fn permissions(&self) -> &[Permission] {
        &self.permissions
    }

    /// Answers approvals by `policy` from now on, including any already
    /// waiting: matching requests get the harness's allow-once or reject
    /// option, sent with the next [`Session::take_transmit`], and a
    /// [`Event::Notice`] says so. Questions are always left to the user,
    /// and so is history replayed on attach. Set it on one client per
    /// session, or several clients answer the same request. `None` stops.
    pub fn set_policy(&mut self, policy: Option<Policy>) -> Vec<Update> {
        self.policy = policy;
        let mut out = Vec::new();
        self.police(&mut out);
        out
    }

    pub fn policy(&self) -> Option<&Policy> {
        self.policy.as_ref()
    }

    pub fn commands(&self) -> &[CommandEntry] {
        self.driver.commands()
    }

    pub fn options(&self) -> &[OptionDef] {
        self.driver.options()
    }

    // ---- internals -----------------------------------------------------------

    /// Answers waiting approvals the policy decides, once each.
    fn police(&mut self, out: &mut Vec<Update>) {
        let Some(policy) = &self.policy else { return };
        if self.is_replaying() || !self.is_alive() {
            return;
        }
        let mut answers = Vec::new();
        for p in &self.permissions {
            if p.kind != BlockKind::Permission || self.policed.contains(&p.request_id) {
                continue;
            }
            let item = p.item_id.as_deref().and_then(|id| self.transcript.get(id));
            let mut request = Request::new(item, p.detail.as_ref());
            request.read_only = p.read_only;
            let Some((decision, _)) = policy.decide(&request, &self.spec.cwd) else {
                continue;
            };
            if let Some(option) = crate::policy::option_for(decision, &p.options) {
                answers.push((
                    p.request_id.clone(),
                    option.id.clone(),
                    decision,
                    p.title.clone(),
                    p.item_id.clone(),
                    p.approval.clone(),
                ));
            }
        }
        for (request_id, option_id, decision, title, item_id, review) in answers {
            self.policed.push(request_id.clone());
            let cmd = Command::AnswerPermission {
                request_id: request_id.clone(),
                option_id,
            };
            let message = match self.driver.command(cmd) {
                Ok(bytes) => {
                    self.transmit.extend(bytes);
                    self.permissions.retain(|p| p.request_id != request_id);
                    // The policy approved what the harness escalated.
                    if decision == Decision::Allow
                        && let Some(id) = item_id
                    {
                        let approval = Approval {
                            approved_by: ApprovedBy::Policy,
                            trigger: None,
                            mode: review.as_ref().and_then(|r| r.mode.clone()),
                        };
                        let event = Event::ItemApproval { id, approval };
                        let item = self.transcript.apply(&event);
                        out.push(Update {
                            event,
                            item,
                            replay: false,
                        });
                    }
                    let verb = match decision {
                        Decision::Allow => "Allowed",
                        Decision::Deny => "Denied",
                    };
                    format!("{verb} by policy: {title}{}", escalation(review.as_ref()))
                }
                Err(e) => format!("Couldn't answer by policy ({title}): {e}"),
            };
            out.push(Update {
                event: Event::Notice { message },
                item: None,
                replay: false,
            });
        }
    }

    fn finish_replay(&mut self) {
        let Some(until) = self.replay_until else { return };
        self.replay_until = Some(until.min(self.offset));
        if self.alive && !self.exited && until > 0 && !self.handshaken {
            let t = self.driver.attach_handshake();
            self.transmit.extend(t);
            self.handshaken = true;
        }
    }

    /// Forgets everything read and replays the log from the start, as a
    /// fresh [`Session::attach`] would.
    fn start_over(&mut self) {
        self.driver = driver_for(&self.spec, true, &self.client_tag);
        self.offset = 0;
        self.replay_until = None;
        self.tracker = StateTracker::new(STALE_MS);
        self.transcript = Transcript::new();
        self.progress = Progress::new();
        self.usage = Usage::default();
        self.spending = Spending::new(self.spec.harness);
        self.quota = None;
        self.quota_at_ms = None;
        self.permissions.clear();
        self.transmit.clear();
        self.pending_prompt = None;
        self.exited = false;
        self.handshaken = false;
        self.last_output_ms = None;
    }

    /// The harness exited with `code`; `stderr` is the last line it wrote
    /// there, shown with a failure (opencode's private server dying).
    fn exit(&mut self, code: Option<i32>, stderr: Option<String>, now_ms: u64, out: &mut Vec<Update>) {
        self.alive = false;
        if self.exited {
            return;
        }
        self.exited = true;
        let replay = self.is_replaying();
        let mut events = vec![Event::Exited { code }];
        events.extend(self.permissions.drain(..).map(|p| Event::PermissionResolved {
            request_id: p.request_id,
        }));
        // 128+N is death by signal N: stopped (by the user, or the host
        // shutting down), not a failure of the harness.
        let (state, message) = match code {
            None | Some(0) => (RunState::Exited, None),
            Some(c) if c > 128 => (RunState::Exited, Some(format!("Stopped (signal {})", c - 128))),
            Some(c) => (
                RunState::Error,
                Some(match stderr {
                    Some(line) => format!("Exited with code {c}: {line}"),
                    None => format!("Exited with code {c}"),
                }),
            ),
        };
        events.push(Event::StateChanged(SessionState {
            state,
            message,
            source: StateSource::Native,
            observed_at_ms: now_ms,
        }));
        self.apply(events, replay, now_ms, out);
        let closed = self.transcript.close_running();
        let done = completions(closed, &self.transcript, replay);
        self.fold_progress(&done, now_ms);
        out.extend(done);
    }

    /// Folds updates into [`Session::progress`], dated like usage: by the
    /// clock live, by the session's start (or the item's own time) in replay.
    fn fold_progress(&mut self, updates: &[Update], now_ms: u64) {
        for u in updates {
            let at = if u.replay { self.spec.created_ms } else { now_ms };
            self.progress.apply(&u.event, at, u.replay);
        }
    }

    fn apply(&mut self, events: Vec<Event>, replay: bool, now_ms: u64, out: &mut Vec<Update>) {
        for mut event in events {
            match &mut event {
                Event::StateChanged(s) => {
                    // Once the process is gone, history replayed after the
                    // status check can't bring it back to life.
                    if self.exited && !matches!(s.state, RunState::Exited | RunState::Error) {
                        continue;
                    }
                    s.observed_at_ms = now_ms;
                    if !self.tracker.observe(s.clone()) {
                        continue;
                    }
                }
                Event::SessionStarted { native_id, model, .. } => {
                    if self.spec.native_id.as_deref() != Some(native_id) {
                        self.spec.native_id = Some(native_id.clone());
                        self.spec_dirty = !replay;
                    }
                    if model.is_some() && self.spec.model.is_none() {
                        self.spec.model.clone_from(model);
                    }
                    if !replay && let Some(prompt) = self.pending_prompt.take() {
                        match self.driver.command(prompt) {
                            Ok(bytes) => {
                                self.prompt_due.store(true, Ordering::Relaxed);
                                self.transmit.extend(bytes);
                            }
                            Err(e) => out.push(Update {
                                event: Event::Notice {
                                    message: format!("Couldn't send the first prompt: {e}"),
                                },
                                item: None,
                                replay,
                            }),
                        }
                    }
                }
                Event::Usage(u) => {
                    merge_usage(&mut self.usage, u);
                    let at = if replay { self.spec.created_ms } else { now_ms };
                    self.spending.record(u, at);
                }
                Event::Quota(q) => {
                    self.quota = Some(q.clone());
                    self.quota_at_ms = Some(if replay { self.spec.created_ms } else { now_ms });
                }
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
                } => {
                    self.permissions.retain(|p| p.request_id != *request_id);
                    self.permissions.push(Permission {
                        request_id: request_id.clone(),
                        title: title.clone(),
                        options: options.clone(),
                        kind: *kind,
                        item_id: item_id.clone(),
                        detail: detail.clone(),
                        native: native.clone(),
                        approval: approval.clone(),
                        read_only: *read_only,
                    });
                }
                Event::PermissionResolved { request_id } => {
                    self.permissions.retain(|p| p.request_id != *request_id);
                }
                Event::TitleChanged { title } if self.spec.title.as_deref() != Some(title.as_str()) => {
                    self.spec.title = Some(title.clone());
                    self.spec_dirty = !replay;
                }
                _ => {}
            }
            let closed = self.transcript.settle(&event);
            let done = completions(closed, &self.transcript, replay);
            self.fold_progress(&done, now_ms);
            out.extend(done);
            let item = self.transcript.apply(&event);
            let at = if replay { self.spec.created_ms } else { now_ms };
            self.progress.apply(&event, at, replay);
            if self.spec.title.is_none()
                && let Some(ItemChange::Completed { id }) = &item
                && let Some(it) = self.transcript.get(id)
                && it.kind == ItemKind::UserMessage
                && !it.text.trim().is_empty()
            {
                self.spec.title = Some(crate::wire::one_line(&it.text, 80));
                self.spec_dirty = !replay;
            }
            out.push(Update { event, item, replay });
        }
    }
}
