//! Async multi-host sync driver (`feature = "ssh"`) connecting [`SyncStore`]
//! to 1..N [`acc_ssh::Host`] instances (local or remote SSH).
//!
//! Uses a single multiplexed [`acc_core::detached::fan_in_script`] stream per
//! host to tail every active session's log and exit file, commits fine-grained
//! [`Patch`]es into [`SyncStore`], broadcasts real-time [`Delta`] frames to
//! frontend subscribers, and drains [`Mutation`]s from the idempotent outbox.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use acc_accounts::status as account_status;
use acc_core::command::Command;
use acc_core::detached::{self, FanInParser, FeedEntry, FeedPath, SessionDir, Status};
use acc_core::harness::{parse_probe, probe_script};
use acc_core::session::{Session, SessionSpec};
use acc_ssh::{Detached, Host, ManagedSession, Output, StreamMsg};
use tokio::sync::{RwLock, broadcast, watch};

use crate::error::{Result, SyncError};
use crate::ingest::{
    ingest_accounts, ingest_listings, ingest_probe, ingest_session_full, ingest_session_updates,
};
use crate::outbox::Mutation;
use crate::patch::Patch;
use crate::protocol::{ClientMsg, Delta, ServerMsg};
use crate::state::{HostConnection, HostRecord};
use crate::store::SyncStore;

/// Configuration for [`SyncEngine`].
#[derive(Debug, Clone)]
pub struct HostSyncConfig {
    /// How often [`SyncEngine::watch_host`] reconciles newly added/removed sessions.
    pub poll_interval: Duration,
    /// Capacity of the [`tokio::sync::broadcast`] channel for live [`Delta`] frames.
    pub broadcast_capacity: usize,
    /// Client tag embedded in ACC request IDs (`[A-Za-z0-9_-]+`).
    pub client_tag: String,
}

impl Default for HostSyncConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(5),
            broadcast_capacity: 256,
            client_tag: "acc-sync".to_owned(),
        }
    }
}

/// Registered host entry managed by [`SyncEngine`].
#[derive(Debug, Clone)]
pub struct HostHandle {
    pub id: String,
    pub label: String,
    pub dest: String,
    pub host: Arc<Host>,
}

/// Multi-host async sync engine owning a [`SyncStore`], host registry, and
/// live [`Delta`] broadcast channel.
#[derive(Debug, Clone)]
pub struct SyncEngine {
    store: Arc<RwLock<SyncStore>>,
    hosts: Arc<RwLock<BTreeMap<String, HostHandle>>>,
    delta_tx: broadcast::Sender<Delta>,
    config: HostSyncConfig,
}

impl SyncEngine {
    /// Creates a new engine wrapping `store`.
    pub fn new(store: SyncStore, config: HostSyncConfig) -> Self {
        let (delta_tx, _) = broadcast::channel(config.broadcast_capacity.max(16));
        Self {
            store: Arc::new(RwLock::new(store)),
            hosts: Arc::new(RwLock::new(BTreeMap::new())),
            delta_tx,
            config,
        }
    }

    /// Access to the underlying [`SyncStore`] (read snapshots, cursors, state).
    pub fn store(&self) -> &Arc<RwLock<SyncStore>> {
        &self.store
    }

    /// Subscribes to live [`Delta`] broadcasts committed by any host or outbox op.
    pub fn subscribe(&self) -> broadcast::Receiver<Delta> {
        self.delta_tx.subscribe()
    }

    /// Commits `patches` into [`SyncStore`] and broadcasts the resulting [`Delta`].
    pub async fn commit(&self, patches: Vec<Patch>) -> Option<Delta> {
        let delta = self.store.write().await.commit(patches)?;
        let _ = self.delta_tx.send(delta.clone());
        Some(delta)
    }

    /// Processes a frontend [`ClientMsg`], broadcasting any optimistic [`Delta`].
    pub async fn handle_client_msg(&self, msg: ClientMsg) -> Vec<ServerMsg> {
        let (replies, delta) = self.store.write().await.handle_client_msg(msg, now_ms());
        if let Some(d) = delta {
            let _ = self.delta_tx.send(d);
        }
        replies
    }

    /// Registers a local or SSH [`Host`] and records it in [`SyncState`].
    pub async fn register_host(
        &self,
        id: impl Into<String>,
        label: impl Into<String>,
        dest: impl Into<String>,
        host: Arc<Host>,
    ) -> Option<Delta> {
        let id = id.into();
        let label = label.into();
        let dest = dest.into();
        self.hosts.write().await.insert(
            id.clone(),
            HostHandle {
                id: id.clone(),
                label: label.clone(),
                dest: dest.clone(),
                host,
            },
        );
        self.commit(vec![Patch::HostUpsert(HostRecord {
            id,
            label,
            dest,
            connection: HostConnection::Disconnected,
            harnesses: Vec::new(),
            accounts: Vec::new(),
            last_sync_ms: None,
        })])
        .await
    }

    /// Returns the registered [`Host`] handle for `host_id`, if present.
    pub async fn host(&self, host_id: &str) -> Option<Arc<Host>> {
        self.hosts.read().await.get(host_id).map(|h| h.host.clone())
    }

    /// Unregisters a host and removes its sessions/flows from [`SyncState`].
    pub async fn unregister_host(&self, host_id: &str) -> Option<Delta> {
        self.hosts.write().await.remove(host_id);
        self.commit(vec![Patch::HostRemove {
            host_id: host_id.to_owned(),
        }])
        .await
    }

    /// Performs one complete sync pass against `host_id`:
    /// 1. Probes installed harnesses (`probe_script`).
    /// 2. Reads offline account sign-in status (`acc_accounts::status::status_script`).
    /// 3. Lists detached sessions and replays any new or updated session logs.
    pub async fn sync_host_once(&self, host_id: &str) -> Result<()> {
        let handle = self
            .hosts
            .read()
            .await
            .get(host_id)
            .cloned()
            .ok_or_else(|| SyncError::UnknownHost(host_id.to_owned()))?;

        self.commit(vec![Patch::HostConnection {
            host_id: host_id.to_owned(),
            connection: HostConnection::Connecting,
            at_ms: None,
        }])
        .await;

        let mut patches = Vec::new();

        // 1. Harness probe.
        match handle.host.exec(&probe_script(), b"").await.and_then(Output::ok) {
            Ok(out) => {
                patches.push(ingest_probe(host_id, parse_probe(&out.stdout_str())));
            }
            Err(e) => {
                self.commit(vec![Patch::HostConnection {
                    host_id: host_id.to_owned(),
                    connection: HostConnection::Offline {
                        error: Some(e.to_string()),
                    },
                    at_ms: Some(now_ms()),
                }])
                .await;
                return Err(SyncError::Host(e.to_string()));
            }
        }

        // 2. Account status (best-effort; never blocks session sync).
        if let Ok(out) = handle
            .host
            .exec(&account_status::status_script(None), b"")
            .await
            .and_then(Output::ok)
        {
            patches.push(ingest_accounts(host_id, account_status::parse(&out.stdout_str())));
        }

        // 3. Detached session listings + replay of newly grown logs.
        let listings = acc_ssh::list(&handle.host)
            .await
            .map_err(|e| SyncError::Host(e.to_string()))?;

        let (known_ids, known_offsets) = {
            let guard = self.store.read().await;
            let offsets = guard.state().session_offsets(host_id);
            let ids: HashSet<String> = offsets.keys().cloned().collect();
            (ids, offsets)
        };

        patches.extend(ingest_listings(host_id, &known_ids, &listings));

        for listing in &listings {
            let Some(spec) = listing.spec_json.as_deref().and_then(SessionSpec::from_json) else {
                continue;
            };
            let prev_offset = known_offsets.get(&listing.id).copied();
            let needs_replay = prev_offset.is_none_or(|off| listing.status.size() > off);
            if !needs_replay {
                continue;
            }
            if let Ok(session) = replay_session_from_host(&handle.host, spec, &self.config.client_tag).await {
                patches.extend(ingest_session_full(
                    host_id,
                    &session,
                    listing.status,
                    listing.modified,
                ));
            }
        }

        patches.push(Patch::HostConnection {
            host_id: host_id.to_owned(),
            connection: HostConnection::Connected,
            at_ms: Some(now_ms()),
        });

        self.commit(patches).await;
        Ok(())
    }

    /// Continuously watches `host_id` over a single multiplexed
    /// [`detached::fan_in_script`] stream, feeding live log chunks into
    /// [`Session`]s and broadcasting incremental [`Delta`] patches until
    /// `shutdown` becomes `true`.
    pub async fn watch_host(&self, host_id: &str, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let handle = self
            .hosts
            .read()
            .await
            .get(host_id)
            .cloned()
            .ok_or_else(|| SyncError::UnknownHost(host_id.to_owned()))?;

        self.sync_host_once(host_id).await?;

        let mut live: HashMap<String, (Session, Status)> = HashMap::new();
        let mut poll_tick = tokio::time::interval(self.config.poll_interval);
        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            if *shutdown.borrow() {
                return Ok(());
            }

            // Reconcile active sessions from host listings.
            let listings = acc_ssh::list(&handle.host)
                .await
                .map_err(|e| SyncError::Host(e.to_string()))?;
            let known_ids: HashSet<String> = self
                .store
                .read()
                .await
                .state()
                .session_offsets(host_id)
                .into_keys()
                .collect();
            let list_patches = ingest_listings(host_id, &known_ids, &listings);
            self.commit(list_patches).await;

            let present: HashSet<String> = listings.iter().map(|l| l.id.clone()).collect();
            live.retain(|id, _| present.contains(id));

            for listing in &listings {
                let Some(spec) = listing.spec_json.as_deref().and_then(SessionSpec::from_json) else {
                    continue;
                };
                if let Some((_, st)) = live.get_mut(&listing.id) {
                    *st = listing.status;
                } else if matches!(listing.status, Status::Alive { .. })
                    && let Ok(session) =
                        replay_session_from_host(&handle.host, spec, &self.config.client_tag).await
                {
                    let patches = ingest_session_full(host_id, &session, listing.status, listing.modified);
                    self.commit(patches).await;
                    live.insert(listing.id.clone(), (session, listing.status));
                }
            }

            if live.is_empty() {
                tokio::select! {
                    _ = poll_tick.tick() => continue,
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            return Ok(());
                        }
                    }
                }
                continue;
            }

            // Build one multiplexed fan-in stream covering every live session's log + exit file.
            let mut entries = Vec::with_capacity(live.len() * 2);
            for (sid, (sess, _)) in &live {
                entries.push(FeedEntry {
                    key: format!("log:{sid}"),
                    path: FeedPath::SessionLog(sid.clone()),
                    offset: sess.offset(),
                });
                entries.push(FeedEntry {
                    key: format!("exit:{sid}"),
                    path: FeedPath::SessionExit(sid.clone()),
                    offset: 0,
                });
            }

            let script = detached::fan_in_script(&entries);
            let mut parser = FanInParser::new(&entries);
            let mut stream = handle
                .host
                .open(&script)
                .await
                .map_err(|e| SyncError::Host(e.to_string()))?;

            loop {
                tokio::select! {
                    msg = stream.recv() => {
                        match msg {
                            StreamMsg::Stdout(bytes) => {
                                let mut patches = Vec::new();
                                for line in parser.feed(&bytes) {
                                    if let Some(sid) = line.key.strip_prefix("log:") {
                                        if let Some((sess, st)) = live.get_mut(sid) {
                                            let updates = sess.feed(&line.bytes, now_ms());
                                            flush_session_outbound(&handle.host, sid, sess).await;
                                            patches.extend(ingest_session_updates(host_id, sess, &updates, *st));
                                        }
                                    } else if let Some(sid) = line.key.strip_prefix("exit:")
                                        && let Some((sess, st)) = live.get_mut(sid)
                                    {
                                        let exit_str = String::from_utf8_lossy(&line.bytes);
                                        let code = exit_str.trim().parse::<i32>().ok();
                                        *st = Status::Exited { code, size: sess.offset() };
                                        let updates = sess.on_exit_file(&exit_str, now_ms());
                                        patches.extend(ingest_session_updates(host_id, sess, &updates, *st));
                                    }
                                }
                                self.commit(patches).await;
                            }
                            StreamMsg::Stderr(_) => {}
                            StreamMsg::Exited(_) | StreamMsg::Lost => break,
                        }
                    }
                    _ = poll_tick.tick() => {
                        // Break to refresh session set if new sessions appeared.
                        let latest = acc_ssh::list(&handle.host).await.unwrap_or_default();
                        let alive_now: HashSet<String> = latest
                            .iter()
                            .filter(|l| matches!(l.status, Status::Alive { .. }))
                            .map(|l| l.id.clone())
                            .collect();
                        let live_ids: HashSet<String> = live.keys().cloned().collect();
                        if alive_now != live_ids {
                            break;
                        }
                    }
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    /// Executes all currently pending operations in the [`SyncStore`] outbox
    /// against their registered hosts, committing acks/failures and returning
    /// every produced [`Delta`].
    pub async fn drain_outbox(&self) -> Vec<Delta> {
        let ready = self.store.read().await.ready_ops();
        let mut emitted = Vec::new();

        for op in ready {
            if let Some(d) = self.store.write().await.mark_op_in_flight(&op.op_id) {
                let _ = self.delta_tx.send(d.clone());
                emitted.push(d);
            }

            let res = self.execute_mutation(&op.mutation).await;
            let final_delta = match res {
                Ok(extra_patches) => {
                    if let Some(d) = self.commit(extra_patches).await {
                        emitted.push(d);
                    }
                    self.store.write().await.ack_op(&op.op_id)
                }
                Err((err, retryable)) => self.store.write().await.fail_op(&op.op_id, err, retryable),
            };
            if let Some(d) = final_delta {
                let _ = self.delta_tx.send(d.clone());
                emitted.push(d);
            }
        }

        emitted
    }

    async fn execute_mutation(&self, mutation: &Mutation) -> std::result::Result<Vec<Patch>, (String, bool)> {
        match mutation {
            Mutation::LaunchSession {
                host_id,
                session_id,
                request,
            } => {
                let host = self.require_host(host_id).await?;
                let managed = ManagedSession::launch(
                    host,
                    session_id,
                    (**request).clone(),
                    &self.config.client_tag,
                    None,
                )
                .await
                .map_err(|e| (e, false))?;
                let patches = ingest_session_full(
                    host_id,
                    managed.session(),
                    Status::Alive {
                        pid: 0,
                        size: managed.session().offset(),
                    },
                    None,
                );
                Ok(patches)
            }
            Mutation::SendCommand {
                host_id,
                session_id,
                command,
            } => {
                let host = self.require_host(host_id).await?;
                send_command_to_host(host, session_id, (**command).clone(), &self.config.client_tag).await?;
                Ok(Vec::new())
            }
            Mutation::AnswerPermission {
                host_id,
                session_id,
                request_id,
                option_id,
            } => {
                let host = self.require_host(host_id).await?;
                send_command_to_host(
                    host,
                    session_id,
                    Command::AnswerPermission {
                        request_id: request_id.clone(),
                        option_id: option_id.clone(),
                    },
                    &self.config.client_tag,
                )
                .await?;
                Ok(Vec::new())
            }
            Mutation::StopSession { host_id, session_id } => {
                let host = self.require_host(host_id).await?;
                let pipe = Detached::attach(host, session_id, 0).map_err(|e| (e.to_string(), false))?;
                pipe.stop().await.map_err(|e| (e.to_string(), e.is_transient()))?;
                Ok(Vec::new())
            }
            Mutation::RemoveSession { host_id, session_id } => {
                let host = self.require_host(host_id).await?;
                let pipe = Detached::attach(host, session_id, 0).map_err(|e| (e.to_string(), false))?;
                pipe.remove()
                    .await
                    .map_err(|e| (e.to_string(), e.is_transient()))?;
                Ok(vec![Patch::SessionRemove {
                    host_id: host_id.clone(),
                    session_id: session_id.clone(),
                }])
            }
            Mutation::ReviveSession { host_id, session_id } => {
                let host = self.require_host(host_id).await?;
                let managed = ManagedSession::revive(host, session_id, &self.config.client_tag, None)
                    .await
                    .map_err(|e| (e, false))?;
                Ok(ingest_session_full(
                    host_id,
                    managed.session(),
                    Status::Alive {
                        pid: 0,
                        size: managed.session().offset(),
                    },
                    None,
                ))
            }
            Mutation::RefreshHost { host_id } => {
                self.sync_host_once(host_id)
                    .await
                    .map_err(|e| (e.to_string(), true))?;
                Ok(Vec::new())
            }
            Mutation::ResolveGate { .. } => Ok(Vec::new()),
        }
    }

    async fn require_host(&self, host_id: &str) -> std::result::Result<Arc<Host>, (String, bool)> {
        self.hosts
            .read()
            .await
            .get(host_id)
            .map(|h| h.host.clone())
            .ok_or_else(|| (format!("unknown host {host_id:?}"), false))
    }
}

async fn replay_session_from_host(host: &Host, spec: SessionSpec, client_tag: &str) -> Result<Session> {
    let mut session = Session::attach(spec, client_tag).map_err(|e| SyncError::Host(e.to_string()))?;
    let status_exec = session.status_exec();
    let status_out = host
        .exec(&status_exec.script, &status_exec.stdin)
        .await
        .and_then(Output::ok)
        .map_err(|e| SyncError::Host(e.to_string()))?;
    let _ = session.on_status(&status_out.stdout_str(), now_ms());

    if let Some(dir) = SessionDir::new(session.id()) {
        let read_out = host
            .exec(&dir.read_script(0), b"")
            .await
            .and_then(Output::ok)
            .map_err(|e| SyncError::Host(e.to_string()))?;
        if !read_out.stdout.is_empty() {
            let _ = session.feed(&read_out.stdout, now_ms());
        }
    }
    Ok(session)
}

async fn send_command_to_host(
    host: Arc<Host>,
    session_id: &str,
    cmd: Command,
    client_tag: &str,
) -> std::result::Result<(), (String, bool)> {
    let mut managed = ManagedSession::attach(host, session_id, None, client_tag, None)
        .await
        .map_err(|e| (e, true))?;
    let _ = managed.send(cmd).await.map_err(|e| (e, false))?;
    Ok(())
}

async fn flush_session_outbound(host: &Arc<Host>, session_id: &str, session: &mut Session) {
    let tx = session.take_transmit();
    if !tx.is_empty()
        && let Ok(pipe) = Detached::attach(host.clone(), session_id, session.offset())
    {
        let _ = pipe.write(&tx).await;
    }
    if let Some(spec_exec) = session.take_spec_write() {
        let _ = host.exec(&spec_exec.script, &spec_exec.stdin).await;
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}
