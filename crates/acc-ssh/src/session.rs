//! A harness session running over a detached SSH session.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use tokio::sync::Mutex;

use acc_core::Event;
use acc_core::command::{Command, CommandEntry, OptionDef};
use acc_core::harness::Harness;
use acc_core::live::{Opening, Session as Core, SessionConfig};
use acc_core::session::{LaunchRequest, SessionSpec};
use acc_core::state::SessionState;

use crate::detached::{Detached, Read};
use crate::host::Host;
use crate::{Error, Result};

/// A harness on a host, driven over SSH: commands in, events out.
///
/// The protocol side is [`acc_core::live::Session`], the same sans-IO
/// type the language bindings wrap; this adds the detached transport and a
/// clock. Methods take `&self`, so one task can wait on
/// [`Session::next_events`] while others [`Session::send`] commands.
pub struct Session {
    pipe: Detached,
    core: StdMutex<Core>,
    /// A reply that couldn't be delivered yet; sent before anything else.
    unsent: Mutex<Vec<u8>>,
    /// The exit was reported; later reads only repeat `Exited`.
    exited: AtomicBool,
    /// Events for the next [`Session::next_events`] (a sandbox that failed).
    queued: StdMutex<Vec<Event>>,
    /// What `spec.json` holds, kept up to date with the harness's events.
    record: StdMutex<Record>,
}

/// `spec.json` as this client knows it, and whether the log is still
/// replaying history.
#[derive(Debug, Default)]
struct Record {
    /// `None` until known (an attached session reads it from the host).
    spec: Option<SessionSpec>,
    /// `spec` changed and hasn't been written yet.
    dirty: bool,
    replay: Replay,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum Replay {
    /// Attached: the log's size (and `spec.json`) are read before the first read.
    Measure,
    /// The log up to this byte was there before the client attached. Replies
    /// the driver makes to it aren't sent: the harness had them, or moved on.
    Until(u64),
    #[default]
    Live,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("pipe", &self.pipe)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Starts the harness detached on the host as session `id`, in
    /// `config.cwd`, and writes the opening handshake. `config.opening` is
    /// [`Opening::New`] or [`Opening::Resume`]; to join a running session
    /// use [`Session::attach`].
    pub async fn launch(host: Arc<Host>, id: &str, config: SessionConfig) -> Result<Self> {
        if config.opening == Opening::Attach {
            return Err(Error::Invalid("launch starts a harness; use attach to join one"));
        }
        let cwd = config.cwd.clone();
        let model = config.model.clone();
        let sandbox = config.sandbox.clone();
        let mut core = Core::new(config);
        let mut spec = SessionSpec::new(id, core.harness(), &cwd, core.launch_spec().clone(), now_ms());
        spec.model = model;
        spec.sandbox = sandbox;
        let pipe = Detached::launch(host, id, core.launch_spec(), &cwd, Some(&spec.to_json())).await?;
        pipe.write(&core.start()).await?;
        let me = Self::from_parts(pipe, core).with_spec(spec);
        if let Some(message) = me.pipe.sandbox().and_then(|a| a.notice()) {
            me.lock_queued().push(Event::Notice { message });
        }
        Ok(me)
    }

    /// Starts session `id` detached on the host from a full
    /// [`LaunchRequest`], as [`acc_core::session::Session::launch`] builds
    /// it: permission mode, launcher, worktree, sandbox (and
    /// `require_sandbox`), system prompt, MCP servers (Claude's from a
    /// private file), spend cap, checkpoints, labels and title are all
    /// honoured, recorded in `spec.json`, and kept by
    /// [`Session::revive`]. The first `prompt` is sent as soon as the
    /// harness can take it. `client_tag` is this client's tag for request
    /// ids (`[A-Za-z0-9_-]`).
    ///
    /// A request the core refuses is [`Error::Request`] (or
    /// [`Error::Driver`] for what the harness can't do); a required sandbox
    /// the host can't apply is [`Error::SandboxUnavailable`].
    pub async fn launch_request(
        host: Arc<Host>,
        id: &str,
        request: LaunchRequest,
        client_tag: &str,
    ) -> Result<Self> {
        if client_tag.is_empty()
            || !client_tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::Invalid("client_tag must be [A-Za-z0-9_-]+"));
        }
        let has_prompt = request.prompt.as_deref().is_some_and(|p| !p.trim().is_empty())
            || !request.attachments.is_empty();
        let prompt = has_prompt.then(|| Command::Prompt {
            text: request.prompt.clone().unwrap_or_default(),
            attachments: request.attachments.clone(),
            synthetic: false,
        });
        let (launched, exec) =
            acc_core::session::Session::launch(request, id, client_tag, now_ms()).map_err(request_err)?;
        let mut core = Core::launched(launched.spec(), client_tag, prompt);
        let pipe = Detached::launch_exec(host, id, &exec).await?;
        pipe.write(&core.start()).await?;
        let me = Self::from_parts(pipe, core).with_spec(launched.spec().clone());
        if let Some(message) = me.pipe.sandbox().and_then(|a| a.notice()) {
            me.lock_queued().push(Event::Notice { message });
        }
        Ok(me)
    }

    /// Starts the harness of session `id` again after it stopped running
    /// (the host rebooted, or it exited), resuming the harness's own session
    /// with what `spec.json` recorded: model, permission, launcher,
    /// worktree, sandbox, title and labels. Output is appended to the same
    /// log, and the returned session reads only this run's. Clients that
    /// followed the earlier run saw it exit; they attach again.
    ///
    /// [`Error::NotResumable`] when the harness never reported its session
    /// id (or the session has no `spec.json`), [`Error::Remote`] while it is
    /// still running.
    pub async fn revive(host: Arc<Host>, id: &str, client_tag: &str) -> Result<Self> {
        let listing = crate::detached::list(&host)
            .await?
            .into_iter()
            .find(|l| l.id == id)
            .ok_or_else(|| Error::NotResumable(id.to_owned()))?;
        let spec = listing
            .spec_json
            .as_deref()
            .and_then(SessionSpec::from_json)
            .ok_or_else(|| Error::NotResumable(id.to_owned()))?;
        let (launched, exec) =
            acc_core::session::Session::revive(&spec, client_tag).map_err(|e| match e {
                acc_core::session::SessionError::NotResumable(id) => Error::NotResumable(id),
                _ => Error::Invalid("the session's spec.json can't be relaunched"),
            })?;
        // The core session's launch and driver keep everything the session
        // started with (permission mode, launcher, system prompt, MCP servers...).
        let mut core = Core::launched(launched.spec(), client_tag, None);
        let pipe = Detached::launch_exec(host, id, &exec).await?;
        pipe.write(&core.start()).await?;
        let me = Self::from_parts(pipe, core).with_spec(launched.spec().clone());
        if let Some(message) = me.pipe.sandbox().and_then(|a| a.notice()) {
            me.lock_queued().push(Event::Notice { message });
        }
        Ok(me)
    }

    /// Rejoins running session `id` from byte `offset` of its log. Nothing is
    /// written: the harness already had its handshake. `config.opening` is
    /// replaced by [`Opening::Attach`].
    ///
    /// Offset 0 replays the whole session, so the driver rebuilds its command
    /// palette, options and pending requests from the traffic. A later offset
    /// is for a client resuming where it left off with the same driver state,
    /// so it only suits [`Session::from_parts`] with a kept core.
    ///
    /// The log the session had when the first [`Session::next_events`]
    /// looked is history: the driver reads it, but replies it makes to it
    /// aren't written to the harness (they were answered, or it moved on).
    /// What the harness reports about itself (its session id, title) still
    /// goes to `spec.json`, once the replay reaches the present.
    pub fn attach(host: Arc<Host>, id: &str, mut config: SessionConfig, offset: u64) -> Result<Self> {
        config.opening = Opening::Attach;
        let me = Self::from_parts(Detached::attach(host, id, offset)?, Core::new(config));
        me.lock_record().replay = Replay::Measure;
        Ok(me)
    }

    /// Wraps an already-configured [`Detached`] and core session. Writes
    /// nothing; the caller sends [`Core::start`] if the harness needs it.
    pub fn from_parts(pipe: Detached, core: Core) -> Self {
        Self {
            pipe,
            core: StdMutex::new(core),
            unsent: Mutex::new(Vec::new()),
            exited: AtomicBool::new(false),
            queued: StdMutex::new(Vec::new()),
            record: StdMutex::new(Record::default()),
        }
    }

    /// Keeps `spec` as the session's `spec.json`: the harness's session id,
    /// model and title are written back to it as they become known, so
    /// [`Session::revive`] can resume the session.
    #[must_use]
    pub fn with_spec(self, spec: SessionSpec) -> Self {
        self.lock_record().spec = Some(spec);
        self
    }

    fn lock_record(&self) -> std::sync::MutexGuard<'_, Record> {
        self.record.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_queued(&self) -> std::sync::MutexGuard<'_, Vec<Event>> {
        self.queued.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the host's sandbox applied, for a session launched with
    /// [`SessionConfig::sandbox`]. A sandbox that couldn't be applied is
    /// also reported as an [`Event::Notice`] by the first
    /// [`Session::next_events`].
    pub fn sandbox(&self) -> Option<acc_core::sandbox::Applied> {
        self.pipe.sandbox().cloned()
    }

    pub fn pipe(&self) -> &Detached {
        &self.pipe
    }

    /// Runs `f` with the core session.
    pub fn with_core<R>(&self, f: impl FnOnce(&mut Core) -> R) -> R {
        let mut core = self.core.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut core)
    }

    pub fn harness(&self) -> Harness {
        self.with_core(|c| c.harness())
    }

    /// The current state, merged across every source by fidelity.
    pub fn state(&self) -> Option<SessionState> {
        self.with_core(|c| c.state().cloned())
    }

    /// Merges a state the embedder saw outside the harness's output.
    /// Returns `true` if the visible state changed.
    pub fn observe(&self, state: SessionState) -> bool {
        self.with_core(|c| c.observe(state))
    }

    /// The harness's own session id, for resume, once known.
    pub fn native_id(&self) -> Option<String> {
        self.with_core(|c| c.native_id().map(str::to_owned))
    }

    /// The command palette. Read again after [`Event::CommandsChanged`].
    pub fn commands(&self) -> Vec<CommandEntry> {
        self.with_core(|c| c.commands().to_vec())
    }

    /// Options and their values. Read again after [`Event::OptionsChanged`].
    pub fn options(&self) -> Vec<OptionDef> {
        self.with_core(|c| c.options().to_vec())
    }

    /// Waits for the next events, reconnecting as needed. Replies the driver
    /// owes the harness (JSON-RPC answers) are written before returning.
    /// Once the harness has exited this returns the exit events, then
    /// `[Exited]` on every later call. While the driver waits for the
    /// harness to fall silent (see [`Core::next_tick_ms`]), what the silence
    /// means comes back too, such as a woken turn completing.
    pub async fn next_events(&self) -> Result<Vec<Event>> {
        let queued = std::mem::take(&mut *self.lock_queued());
        if !queued.is_empty() {
            return Ok(queued);
        }
        self.measure().await?;
        self.flush().await?;
        self.save_spec().await;
        loop {
            let read = match self.with_core(|c| c.next_tick_ms()) {
                // `Detached::read` loses nothing when dropped: the offset
                // only moves once bytes are returned.
                Some(at) => {
                    let wait = Duration::from_millis(at.saturating_sub(now_ms()));
                    match tokio::time::timeout(wait, self.pipe.read()).await {
                        Ok(read) => read?,
                        Err(_) => {
                            let events = self.with_core(|c| c.tick(now_ms()));
                            if !events.is_empty() {
                                return Ok(events);
                            }
                            // Nothing came of it; don't spin on a past deadline.
                            self.pipe.read().await?
                        }
                    }
                }
                None => self.pipe.read().await?,
            };
            match read {
                Read::Data(bytes) => {
                    let got = self.with_core(|c| c.receive(&bytes, now_ms()));
                    if self.take(&got.events) {
                        match self.pipe.write(&got.transmit).await {
                            // The harness can exit right after asking; the log
                            // still has to be read to the end.
                            Ok(()) | Err(Error::NotRunning(_)) => {}
                            // Keep the events; the reply goes out on the next call.
                            Err(_) => self.unsent.lock().await.extend(got.transmit),
                        }
                    }
                    self.save_spec().await;
                    if !got.events.is_empty() {
                        return Ok(got.events);
                    }
                }
                Read::Exited(code) => {
                    if self.exited.swap(true, Ordering::AcqRel) {
                        return Ok(vec![Event::Exited { code }]);
                    }
                    return Ok(self.with_core(|c| c.exited(code, now_ms())));
                }
            }
        }
    }

    /// Sends a command to the harness.
    pub async fn send(&self, cmd: Command) -> Result<()> {
        self.flush().await?;
        let bytes = self.with_core(|c| c.send(cmd))?;
        self.pipe.write(&bytes).await
    }
}

impl Session {
    /// For an attached session, before its first read: how much of the log
    /// is history, and what `spec.json` holds.
    async fn measure(&self) -> Result<()> {
        if self.lock_record().replay != Replay::Measure {
            return Ok(());
        }
        let id = self.pipe.id();
        let listing = crate::detached::list(self.pipe.host())
            .await?
            .into_iter()
            .find(|l| l.id == id);
        let mut record = self.lock_record();
        let (size, spec) = listing.map_or((0, None), |l| {
            (
                l.status.size(),
                l.spec_json.as_deref().and_then(SessionSpec::from_json),
            )
        });
        record.replay = if self.pipe.offset() < size {
            Replay::Until(size)
        } else {
            Replay::Live
        };
        if record.spec.is_none() {
            record.spec = spec;
        }
        Ok(())
    }

    /// Records what `events` tell about the session in its spec. Returns
    /// `false` while they come from history, whose replies aren't sent. A
    /// read that reaches past the history is live: what it asks for may
    /// still be waiting.
    fn take(&self, events: &[Event]) -> bool {
        let mut record = self.lock_record();
        let r = &mut *record;
        if let Some(spec) = r.spec.as_mut() {
            for event in events {
                r.dirty |= spec.record(event);
            }
        }
        match r.replay {
            Replay::Until(end) if self.pipe.offset() < end => false,
            Replay::Until(end) => {
                r.replay = Replay::Live;
                self.pipe.offset() > end
            }
            _ => true,
        }
    }

    /// Writes `spec.json` if it changed. A failed write is tried again on
    /// the next read; it doesn't hold up the events.
    async fn save_spec(&self) {
        let spec = {
            let mut record = self.lock_record();
            if !record.dirty || record.replay != Replay::Live {
                return;
            }
            record.dirty = false;
            record.spec.clone()
        };
        let Some(spec) = spec else { return };
        if self.pipe.write_spec(&spec).await.is_err() {
            self.lock_record().dirty = true;
        }
    }

    /// Delivers a reply that failed earlier, keeping the harness's input in order.
    async fn flush(&self) -> Result<()> {
        let mut unsent = self.unsent.lock().await;
        if unsent.is_empty() {
            return Ok(());
        }
        match self.pipe.write(&unsent).await {
            Ok(()) | Err(Error::NotRunning(_)) => {
                unsent.clear();
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
}

fn request_err(e: acc_core::session::SessionError) -> Error {
    match e {
        acc_core::session::SessionError::Driver(e) => Error::Driver(e),
        acc_core::session::SessionError::InvalidId(id) => Error::InvalidId(id),
        e => Error::Request(e.to_string()),
    }
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
