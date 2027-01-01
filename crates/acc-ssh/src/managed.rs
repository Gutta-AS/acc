//! Managed runtime around `acc_core::session::Session` + `Host` + `Detached`.
//!
//! Exercises the exact same `acc_core::session::Session` state machine that
//! Swift, Kotlin, WASM, and Node clients use (full `LaunchRequest`, `Policy`,
//! `Transcript`, `Progress`, snapshots, and `Outbound::Relaunch`), with
//! optional wire recording (`WireRecorder`) to capture `in.ndjson`,
//! `out.ndjson`, `err.txt`, `events.ndjson`, `unrecognized.ndjson`,
//! `spec.json`, and `transcript.json`.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use acc_core::Event;
use acc_core::command::Command;
use acc_core::detached::{EXIT_NO_SANDBOX, EXIT_NOT_RUNNING, SessionDir, Status, parse_sandbox};
use acc_core::exec::Exec;
use acc_core::sandbox::Applied;
use acc_core::session::{LaunchRequest, Outbound, Session, SessionSpec, Update};

use crate::detached::{Detached, Read, inspect_one};
use crate::host::{Host, Output};

static RELAUNCH_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn new_relaunch_id() -> String {
    let seq = RELAUNCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = now_ms() % 1_000_000_000;
    format!("s-{ts:x}-{seq}")
}

/// Captures exact wire traffic and decoded events to a directory for
/// debugging and turning failing runs into regression fixtures.
#[derive(Debug)]
pub struct WireRecorder {
    dir: PathBuf,
    in_file: File,
    out_file: File,
    events_file: File,
    unrecognized_file: File,
}

impl WireRecorder {
    pub fn create(dir: impl AsRef<Path>) -> Result<Self, String> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir).map_err(|e| format!("create record dir {}: {e}", dir.display()))?;
        let open = |name: &str| {
            OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(dir.join(name))
                .map_err(|e| format!("open {name}: {e}"))
        };
        Ok(Self {
            in_file: open("in.ndjson")?,
            out_file: open("out.ndjson")?,
            events_file: open("events.ndjson")?,
            unrecognized_file: open("unrecognized.ndjson")?,
            dir,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn record_in(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            let _ = self.in_file.write_all(bytes);
            let _ = self.in_file.flush();
        }
    }

    pub fn record_out(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            let _ = self.out_file.write_all(bytes);
            let _ = self.out_file.flush();
        }
    }

    pub fn record_updates(&mut self, updates: &[Update]) {
        for u in updates {
            if let Ok(line) = serde_json::to_string(&u.event) {
                let _ = writeln!(self.events_file, "{line}");
            }
            if matches!(u.event, Event::Unrecognized { .. })
                && let Ok(line) = serde_json::to_string(&u.event)
            {
                let _ = writeln!(self.unrecognized_file, "{line}");
            }
        }
        let _ = self.events_file.flush();
        let _ = self.unrecognized_file.flush();
    }

    pub fn write_spec(&self, spec: &SessionSpec) {
        if let Ok(pretty) = serde_json::to_string_pretty(spec) {
            let _ = fs::write(self.dir.join("spec.json"), pretty);
        }
    }

    pub fn write_transcript(&self, session: &Session) {
        if let Ok(pretty) = serde_json::to_string_pretty(session.transcript()) {
            let _ = fs::write(self.dir.join("transcript.json"), pretty);
        }
    }

    pub fn write_stderr(&self, text: &str) {
        let _ = fs::write(self.dir.join("err.txt"), text);
    }
}

/// What a single poll of [`ManagedSession::next`] returned.
#[derive(Debug)]
pub enum PollResult {
    Updates(Vec<Update>),
    Exited(Option<i32>, Vec<Update>),
    TimedOut,
}

/// What [`ManagedSession::wait`] saw, for [`ManagedSession::handle`].
#[derive(Debug)]
pub enum Ready {
    Pending,
    AlreadyExited,
    Read(Read),
    Tick,
    TimedOut,
}

/// Live driver around [`acc_core::session::Session`] on a [`Host`] (local or SSH).
#[derive(Debug)]
pub struct ManagedSession {
    host: Arc<Host>,
    session: Session,
    pipe: Detached,
    client_tag: String,
    recorder: Option<WireRecorder>,
    exited: bool,
    pending_updates: Vec<Update>,
    unrecognized: Vec<Event>,
    /// Sessions this one was relaunched from (fork, handoff, restart-only
    /// options), for [`Self::stop_all`] and [`Self::remove_all`].
    earlier: Vec<Earlier>,
}

/// How to stop and to remove a session that was relaunched from.
#[derive(Debug)]
struct Earlier {
    stop: Exec,
    remove: Exec,
}

impl ManagedSession {
    /// Launches a new detached session from a full [`LaunchRequest`].
    pub async fn launch(
        host: Arc<Host>,
        id: &str,
        req: LaunchRequest,
        client_tag: &str,
        mut recorder: Option<WireRecorder>,
    ) -> Result<Self, String> {
        let (mut session, exec) =
            Session::launch(req, id, client_tag, now_ms()).map_err(|e| e.to_string())?;
        let out = host
            .exec(&exec.script, &exec.stdin)
            .await
            .map_err(|e| format!("launch on host: {e}"))?;
        if out.code == Some(EXIT_NO_SANDBOX) {
            let stdout = out.stdout_str();
            let reason = match parse_sandbox(&stdout) {
                Some(Applied::None { reason }) => reason,
                _ => String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            };
            return Err(format!("sandbox required but unavailable: {reason}"));
        }
        let out = out.ok().map_err(|e| format!("launch on host: {e}"))?;
        let mut pending_updates = session.on_launched(&out.stdout_str());
        if let Some(rec) = recorder.as_mut() {
            rec.write_spec(session.spec());
            rec.record_updates(&pending_updates);
        }
        let pipe = Detached::attach(host.clone(), id, session.offset()).map_err(|e| e.to_string())?;
        let mut me = Self {
            host,
            session,
            pipe,
            client_tag: client_tag.to_owned(),
            recorder,
            exited: false,
            pending_updates: Vec::new(),
            unrecognized: Vec::new(),
            earlier: Vec::new(),
        };
        me.flush_transmit().await?;
        pending_updates.extend(me.session.take_updates(now_ms()));
        me.collect_unrecognized(&pending_updates);
        me.pending_updates = pending_updates;
        Ok(me)
    }

    /// Attaches to an existing detached session, optionally restoring from a
    /// saved `Session::snapshot()` JSON string.
    pub async fn attach(
        host: Arc<Host>,
        id: &str,
        snapshot: Option<&str>,
        client_tag: &str,
        mut recorder: Option<WireRecorder>,
    ) -> Result<Self, String> {
        let dir = SessionDir::new(id).ok_or_else(|| format!("invalid session id {id:?}"))?;
        let (status, spec_json) = inspect_one(&host, &dir)
            .await
            .map_err(|e| format!("inspect session {id:?}: {e}"))?;
        if status == Status::Missing {
            return Err(format!("no session {id:?} on the host"));
        }
        let spec = spec_json
            .as_deref()
            .and_then(SessionSpec::from_json)
            .ok_or_else(|| format!("session {id:?} has no valid spec.json"))?;
        let mut session = match snapshot {
            Some(snap) => Session::restore(snap, spec).map_err(|e| e.to_string())?,
            None => Session::attach(spec, client_tag).map_err(|e| e.to_string())?,
        };
        let status_exec = session.status_exec();
        let status_out = host
            .exec(&status_exec.script, &status_exec.stdin)
            .await
            .and_then(Output::ok)
            .map_err(|e| format!("session status: {e}"))?;
        let pending_updates = session.on_status(&status_out.stdout_str(), now_ms());
        if let Some(rec) = recorder.as_mut() {
            rec.write_spec(session.spec());
            rec.record_updates(&pending_updates);
        }
        let pipe = Detached::attach(host.clone(), id, session.offset()).map_err(|e| e.to_string())?;
        let mut me = Self {
            host,
            session,
            pipe,
            client_tag: client_tag.to_owned(),
            recorder,
            exited: false,
            pending_updates: Vec::new(),
            unrecognized: Vec::new(),
            earlier: Vec::new(),
        };
        me.collect_unrecognized(&pending_updates);
        me.pending_updates = pending_updates;
        me.flush_transmit().await?;
        Ok(me)
    }

    /// Revives an interrupted or exited session under the same id.
    pub async fn revive(
        host: Arc<Host>,
        id: &str,
        client_tag: &str,
        mut recorder: Option<WireRecorder>,
    ) -> Result<Self, String> {
        let dir = SessionDir::new(id).ok_or_else(|| format!("invalid session id {id:?}"))?;
        let (status, spec_json) = inspect_one(&host, &dir)
            .await
            .map_err(|e| format!("inspect session {id:?}: {e}"))?;
        if status == Status::Missing {
            return Err(format!("no session {id:?} on the host"));
        }
        let spec = spec_json
            .as_deref()
            .and_then(SessionSpec::from_json)
            .ok_or_else(|| format!("session {id:?} has no valid spec.json"))?;
        let (mut session, exec) = Session::revive(&spec, client_tag).map_err(|e| e.to_string())?;
        let out = host
            .exec(&exec.script, &exec.stdin)
            .await
            .map_err(|e| format!("revive on host: {e}"))?;
        if out.code == Some(EXIT_NO_SANDBOX) {
            let stdout = out.stdout_str();
            let reason = match parse_sandbox(&stdout) {
                Some(Applied::None { reason }) => reason,
                _ => String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            };
            return Err(format!("sandbox required but unavailable: {reason}"));
        }
        let out = out.ok().map_err(|e| format!("revive on host: {e}"))?;
        let pending_updates = session.on_launched(&out.stdout_str());
        if let Some(rec) = recorder.as_mut() {
            rec.write_spec(session.spec());
            rec.record_updates(&pending_updates);
        }
        let pipe = Detached::attach(host.clone(), id, session.offset()).map_err(|e| e.to_string())?;
        let mut me = Self {
            host,
            session,
            pipe,
            client_tag: client_tag.to_owned(),
            recorder,
            exited: false,
            pending_updates: Vec::new(),
            unrecognized: Vec::new(),
            earlier: Vec::new(),
        };
        me.collect_unrecognized(&pending_updates);
        me.pending_updates = pending_updates;
        me.flush_transmit().await?;
        Ok(me)
    }

    pub fn id(&self) -> &str {
        self.session.id()
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    pub fn is_exited(&self) -> bool {
        self.exited
    }

    pub fn unrecognized(&self) -> &[Event] {
        &self.unrecognized
    }

    pub fn recorder_mut(&mut self) -> Option<&mut WireRecorder> {
        self.recorder.as_mut()
    }

    fn collect_unrecognized(&mut self, updates: &[Update]) {
        for u in updates {
            if matches!(u.event, Event::Unrecognized { .. }) {
                self.unrecognized.push(u.event.clone());
            }
        }
    }

    async fn write_input(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        if let Some(rec) = self.recorder.as_mut() {
            rec.record_in(&bytes);
        }
        let exec = self.session.input_exec(bytes);
        let out = self
            .host
            .exec(&exec.script, &exec.stdin)
            .await
            .map_err(|e| format!("write to harness: {e}"))?;
        if out.code == Some(EXIT_NOT_RUNNING) {
            return Ok(());
        }
        out.ok().map(drop).map_err(|e| format!("write to harness: {e}"))
    }

    pub async fn flush_transmit(&mut self) -> Result<(), String> {
        let tx = self.session.take_transmit();
        if !tx.is_empty() {
            self.write_input(tx).await?;
        }
        if let Some(spec_exec) = self.session.take_spec_write() {
            if let Some(rec) = self.recorder.as_ref() {
                rec.write_spec(self.session.spec());
            }
            let _ = self.host.exec(&spec_exec.script, &spec_exec.stdin).await;
        }
        Ok(())
    }

    /// Sends a canonical `Command`, handling `Outbound::Relaunch` transparently.
    pub async fn send(&mut self, cmd: Command) -> Result<(Vec<Update>, Option<String>), String> {
        let outbound = self.session.command(cmd).map_err(|e| e.to_string())?;
        match outbound {
            Outbound::Send(bytes) => {
                self.write_input(bytes).await?;
                let updates = self.session.take_updates(now_ms());
                if let Some(rec) = self.recorder.as_mut() {
                    rec.record_updates(&updates);
                }
                self.collect_unrecognized(&updates);
                self.flush_transmit().await?;
                Ok((updates, None))
            }
            Outbound::Relaunch(req) => {
                let replaces = req.replaces_parent;
                if replaces {
                    let _ = self.stop().await;
                }
                let new_id = new_relaunch_id();
                let (mut next, exec) =
                    Session::launch(req, &new_id, &self.client_tag, now_ms()).map_err(|e| e.to_string())?;
                if let Some(policy) = self.session.policy().cloned() {
                    let _ = next.set_policy(Some(policy));
                }
                let out = self
                    .host
                    .exec(&exec.script, &exec.stdin)
                    .await
                    .and_then(Output::ok)
                    .map_err(|e| format!("relaunch on host: {e}"))?;
                let mut updates = next.on_launched(&out.stdout_str());
                let pipe =
                    Detached::attach(self.host.clone(), &new_id, next.offset()).map_err(|e| e.to_string())?;
                self.earlier.push(Earlier {
                    stop: self.session.kill_exec(),
                    remove: self.session.remove_exec(),
                });
                self.session = next;
                self.pipe = pipe;
                self.exited = false;
                if let Some(rec) = self.recorder.as_mut() {
                    rec.write_spec(self.session.spec());
                    rec.record_updates(&updates);
                }
                self.flush_transmit().await?;
                updates.extend(self.session.take_updates(now_ms()));
                self.collect_unrecognized(&updates);
                Ok((updates, Some(new_id)))
            }
        }
    }

    /// Waits for the next thing to handle, without acting on it.
    ///
    /// Cancel-safe: dropping the future loses nothing, so it can sit in a
    /// `select!`. Pass what it returns to [`Self::handle`], which is not, and
    /// so must run to completion.
    pub async fn wait(&mut self, max_wait: Option<Duration>) -> Result<Ready, String> {
        if !self.pending_updates.is_empty() {
            return Ok(Ready::Pending);
        }
        if self.exited {
            return Ok(Ready::AlreadyExited);
        }
        let tick_wait = self
            .session
            .next_tick_ms()
            .map(|at| Duration::from_millis(at.saturating_sub(now_ms())));
        let (wait, on_timeout) = match (tick_wait, max_wait) {
            (Some(t), Some(r)) if t > r => (r, Ready::TimedOut),
            (Some(t), _) => (t, Ready::Tick),
            (None, Some(r)) => (r, Ready::TimedOut),
            (None, None) => return self.pipe.read().await.map(Ready::Read).map_err(|e| e.to_string()),
        };
        match tokio::time::timeout(wait, self.pipe.read()).await {
            Ok(read) => read.map(Ready::Read).map_err(|e| e.to_string()),
            Err(_) => Ok(on_timeout),
        }
    }

    /// Acts on what [`Self::wait`] returned: feeds the session and writes its
    /// replies. `None` when there is nothing to report yet.
    pub async fn handle(&mut self, ready: Ready) -> Result<Option<PollResult>, String> {
        let updates = match ready {
            Ready::Pending => {
                let updates = std::mem::take(&mut self.pending_updates);
                return Ok(Some(PollResult::Updates(updates)));
            }
            Ready::AlreadyExited => return Ok(Some(PollResult::Exited(None, Vec::new()))),
            Ready::TimedOut => return Ok(Some(PollResult::TimedOut)),
            Ready::Tick => self.session.tick(now_ms()),
            Ready::Read(Read::Data(bytes)) => {
                if let Some(rec) = self.recorder.as_mut() {
                    rec.record_out(&bytes);
                }
                self.session.feed(&bytes, now_ms())
            }
            Ready::Read(Read::Exited(code)) => {
                self.exited = true;
                let exit_text = code.map_or_else(String::new, |c| c.to_string());
                let updates = self.session.on_exit_file(&exit_text, now_ms());
                if let Some(rec) = self.recorder.as_mut() {
                    rec.record_updates(&updates);
                    rec.write_transcript(&self.session);
                }
                self.collect_unrecognized(&updates);
                self.capture_stderr_to_recorder().await;
                return Ok(Some(PollResult::Exited(code, updates)));
            }
        };
        if let Some(rec) = self.recorder.as_mut() {
            rec.record_updates(&updates);
        }
        self.collect_unrecognized(&updates);
        self.flush_transmit().await?;
        Ok((!updates.is_empty()).then_some(PollResult::Updates(updates)))
    }

    /// [`Self::wait`] and [`Self::handle`] until there is something to
    /// report. Not cancel-safe.
    pub async fn next(&mut self, max_wait: Option<Duration>) -> Result<PollResult, String> {
        let deadline = max_wait.map(|d| tokio::time::Instant::now() + d);
        loop {
            let remaining = deadline.map(|dl| dl.saturating_duration_since(tokio::time::Instant::now()));
            let ready = self.wait(remaining).await?;
            if let Some(result) = self.handle(ready).await? {
                return Ok(result);
            }
        }
    }

    pub async fn read_stderr(&mut self) -> String {
        let Some(dir) = SessionDir::new(self.id()) else {
            return String::new();
        };
        let err_path = format!("\"$HOME\"/{}/{}/err", acc_core::detached::ROOT, dir.id());
        let script = format!("f={err_path}; [ -f \"$f\" ] && cat \"$f\"; true\n");
        self.host
            .exec(&script, b"")
            .await
            .ok()
            .map(|o| o.stdout_str())
            .unwrap_or_default()
    }

    pub async fn capture_stderr_to_recorder(&mut self) {
        if self.recorder.is_none() {
            return;
        }
        let err = self.read_stderr().await;
        if let Some(rec) = self.recorder.as_ref() {
            rec.write_stderr(&err);
            rec.write_spec(self.session.spec());
            rec.write_transcript(&self.session);
        }
    }

    pub async fn stop(&mut self) -> Result<(), String> {
        let exec = self.session.kill_exec();
        self.host
            .exec(&exec.script, &exec.stdin)
            .await
            .map(drop)
            .map_err(|e| format!("stop session: {e}"))
    }

    pub async fn remove(&mut self) -> Result<(), String> {
        let exec = self.session.remove_exec();
        self.host
            .exec(&exec.script, &exec.stdin)
            .await
            .map(drop)
            .map_err(|e| format!("remove session: {e}"))
    }

    /// Stops the session and those it was relaunched from: a fork leaves its
    /// original running. Tries them all; returns the first error.
    pub async fn stop_all(&mut self) -> Result<(), String> {
        let mut result = if self.exited { Ok(()) } else { self.stop().await };
        let host = self.host.clone();
        for e in &self.earlier {
            result = result.and(run_earlier(&host, &e.stop, "stop").await);
        }
        result
    }

    /// Removes the session and those it was relaunched from, stopping what
    /// still runs. Tries them all; returns the first error.
    pub async fn remove_all(&mut self) -> Result<(), String> {
        let mut result = self.remove().await;
        let host = self.host.clone();
        for e in &self.earlier {
            result = result.and(run_earlier(&host, &e.remove, "remove").await);
        }
        result
    }
}

async fn run_earlier(host: &Host, exec: &Exec, what: &str) -> Result<(), String> {
    host.exec(&exec.script, &exec.stdin)
        .await
        .map(drop)
        .map_err(|e| format!("{what} earlier session: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorder_splits_the_wire_and_flags_unrecognized_events() {
        let dir = std::env::temp_dir().join(format!("acc-ssh-rec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
        let update = |event| Update {
            event,
            replay: false,
            item: None,
        };

        let mut rec = WireRecorder::create(&dir).unwrap();
        rec.record_in(b"in 1\n");
        rec.record_in(b"in 2\n");
        rec.record_out(b"out\n");
        rec.record_updates(&[
            update(Event::TurnCompleted),
            update(Event::Unrecognized { raw: "??".into() }),
        ]);
        assert_eq!(read("in.ndjson"), "in 1\nin 2\n");
        assert_eq!(read("out.ndjson"), "out\n");
        assert_eq!(read("events.ndjson").lines().count(), 2);
        let odd: Vec<Event> = read("unrecognized.ndjson")
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(odd, [Event::Unrecognized { raw: "??".into() }]);

        // Recording into the same directory again starts over.
        drop(rec);
        WireRecorder::create(&dir).unwrap();
        assert_eq!(read("in.ndjson"), "");
        assert_eq!(read("events.ndjson"), "");
        let _ = fs::remove_dir_all(&dir);
    }
}
