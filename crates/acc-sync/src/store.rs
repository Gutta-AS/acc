//! Sans-IO reactive sync store: normalized [`SyncState`], monotonic revision
//! counter, bounded patch journal for cursor catch-up, and idempotent [`Outbox`].

use std::collections::VecDeque;

use crate::error::{Result, SyncError};
use crate::outbox::{EnqueueOutcome, Mutation, OpRecord, OpState, Outbox};
use crate::patch::{Patch, apply_patch};
use crate::protocol::{CatchUp, ClientMsg, Cursor, Delta, ServerMsg, SubscriptionFilter};
use crate::state::{SYNC_SNAPSHOT_VERSION, SyncSnapshot, SyncState};

/// Default number of committed [`Delta`] revisions retained in memory for
/// incremental cursor catch-up before falling back to a full snapshot.
pub const DEFAULT_JOURNAL_CAPACITY: usize = 2048;

/// Sans-IO local-first sync engine core.
///
/// Owns zero sockets, threads, or filesystem handles. Feed it patches from
/// [`crate::ingest`] (or remote `Delta`s), serve subscribers with
/// [`Self::since`] / [`Self::handle_client_msg`], and drain [`Self::ready_ops`]
/// to any host transport.
#[derive(Debug, Clone)]
pub struct SyncStore {
    seq: u64,
    state: SyncState,
    journal: VecDeque<Delta>,
    journal_capacity: usize,
    outbox: Outbox,
}

impl Default for SyncStore {
    fn default() -> Self {
        Self::new(DEFAULT_JOURNAL_CAPACITY)
    }
}

impl SyncStore {
    /// Creates an empty store retaining up to `journal_capacity` revision deltas.
    pub fn new(journal_capacity: usize) -> Self {
        Self {
            seq: 0,
            state: SyncState::default(),
            journal: VecDeque::new(),
            journal_capacity: journal_capacity.max(1),
            outbox: Outbox::default(),
        }
    }

    /// Restores a store from a persisted [`SyncSnapshot`] (e.g. cold start from
    /// SQLite, IndexedDB, or a JSON file).
    pub fn restore(snapshot: SyncSnapshot, journal_capacity: usize) -> Result<Self> {
        if snapshot.version != SYNC_SNAPSHOT_VERSION {
            return Err(SyncError::UnsupportedSnapshotVersion {
                found: snapshot.version,
                expected: SYNC_SNAPSHOT_VERSION,
            });
        }
        Ok(Self {
            seq: snapshot.seq,
            state: snapshot.state,
            journal: VecDeque::new(),
            journal_capacity: journal_capacity.max(1),
            outbox: Outbox::default(),
        })
    }

    /// Captures a portable [`SyncSnapshot`] at the current revision.
    pub fn snapshot(&self) -> SyncSnapshot {
        SyncSnapshot {
            version: SYNC_SNAPSHOT_VERSION,
            seq: self.seq,
            state: self.state.clone(),
        }
    }

    /// Current monotonic revision number (`0` before any patches are committed).
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Current cursor matching [`Self::seq`].
    pub fn cursor(&self) -> Cursor {
        Cursor(self.seq)
    }

    /// Read-only view of the normalized state graph.
    pub fn state(&self) -> &SyncState {
        &self.state
    }

    /// Applies `patches` atomically, advances `seq` by 1, appends a [`Delta`] to
    /// the bounded journal, and returns it. Returns `None` if `patches` is empty.
    pub fn commit(&mut self, patches: Vec<Patch>) -> Option<Delta> {
        if patches.is_empty() {
            return None;
        }
        for patch in &patches {
            apply_patch(&mut self.state, patch);
        }
        self.seq = self.seq.saturating_add(1);
        let delta = Delta {
            seq: self.seq,
            patches,
        };
        self.journal.push_back(delta.clone());
        while self.journal.len() > self.journal_capacity {
            self.journal.pop_front();
        }
        Some(delta)
    }

    /// Applies a remote [`Delta`] received from a sync hub/server onto a local
    /// client mirror, advancing `seq`.
    pub fn apply_remote_delta(&mut self, delta: &Delta) {
        if delta.seq <= self.seq {
            return;
        }
        for patch in &delta.patches {
            apply_patch(&mut self.state, patch);
        }
        self.seq = delta.seq;
    }

    /// Applies one [`ServerMsg`] received from a sync hub onto this local
    /// mirror (`Snapshot`, `Delta`, `UpToDate`, `Ack`). Returns `true` if
    /// local state changed.
    pub fn apply_server_msg(&mut self, msg: &ServerMsg) -> bool {
        match msg {
            ServerMsg::Snapshot { seq, state } => {
                self.state = state.clone();
                self.seq = *seq;
                self.journal.clear();
                true
            }
            ServerMsg::Delta(delta) => {
                if delta.seq <= self.seq {
                    return false;
                }
                self.apply_remote_delta(delta);
                true
            }
            ServerMsg::UpToDate { seq } => {
                if *seq > self.seq {
                    self.seq = *seq;
                }
                false
            }
            ServerMsg::Ack { op_id, state, .. } => {
                if let Some(op) = self.state.ops.get_mut(op_id) {
                    op.state = state.clone();
                    return true;
                }
                false
            }
            ServerMsg::Pong { .. } | ServerMsg::Error { .. } => false,
        }
    }

    /// Computes what a subscriber at `cursor` needs in order to catch up to
    /// [`Self::seq`], applying `filter` to both snapshots and incremental deltas.
    pub fn since(&self, cursor: Cursor, filter: &SubscriptionFilter) -> CatchUp {
        if cursor.0 == self.seq && cursor.0 > 0 {
            return CatchUp::UpToDate { seq: self.seq };
        }
        if cursor.0 == 0 || cursor.0 > self.seq {
            return CatchUp::Snapshot {
                seq: self.seq,
                state: filter.filter_state(&self.state),
            };
        }

        let oldest_available = self.journal.front().map(|d| d.seq);
        let can_replay = oldest_available.is_some_and(|oldest| cursor.0.saturating_add(1) >= oldest);
        if !can_replay {
            return CatchUp::Snapshot {
                seq: self.seq,
                state: filter.filter_state(&self.state),
            };
        }

        let deltas: Vec<Delta> = self
            .journal
            .iter()
            .filter(|d| d.seq > cursor.0)
            .filter_map(|d| {
                let patches: Vec<Patch> = d
                    .patches
                    .iter()
                    .filter(|p| filter.matches_patch(p))
                    .cloned()
                    .collect();
                (!patches.is_empty()).then_some(Delta { seq: d.seq, patches })
            })
            .collect();

        if deltas.is_empty() {
            CatchUp::UpToDate { seq: self.seq }
        } else {
            CatchUp::Deltas {
                seq: self.seq,
                deltas,
            }
        }
    }

    /// Enqueues a client mutation idempotently under `op_id`, committing an
    /// optimistic patch immediately (e.g. `OpUpsert`, and optimistic permission
    /// or gate dismissal).
    pub fn dispatch(&mut self, op_id: String, mutation: Mutation, now_ms: u64) -> (OpState, Option<Delta>) {
        match self.outbox.enqueue(op_id, mutation, now_ms) {
            EnqueueOutcome::Duplicate(state) => (state, None),
            EnqueueOutcome::Accepted(rec) => {
                let mut patches = Vec::new();
                match &rec.mutation {
                    Mutation::AnswerPermission {
                        host_id,
                        session_id,
                        request_id,
                        ..
                    } => {
                        patches.push(Patch::PermissionResolve {
                            host_id: host_id.clone(),
                            session_id: session_id.clone(),
                            request_id: request_id.clone(),
                        });
                    }
                    Mutation::ResolveGate { run_id, task_id, .. } => {
                        patches.push(Patch::FlowGateResolve {
                            run_id: run_id.clone(),
                            task_id: task_id.clone(),
                        });
                    }
                    _ => {}
                }
                patches.push(Patch::OpUpsert(Box::new(rec)));
                let delta = self.commit(patches);
                (OpState::Pending, delta)
            }
        }
    }

    /// Returns all pending outbox operations ready to be executed by a host driver.
    pub fn ready_ops(&self) -> Vec<OpRecord> {
        self.outbox.ready()
    }

    /// Marks an outbox operation as in-flight and commits the status update.
    pub fn mark_op_in_flight(&mut self, op_id: &str) -> Option<Delta> {
        let rec = self.outbox.mark_in_flight(op_id)?;
        self.commit(vec![Patch::OpUpsert(Box::new(rec))])
    }

    /// Acknowledges an outbox operation and commits its `Acked` state.
    pub fn ack_op(&mut self, op_id: &str) -> Option<Delta> {
        let next_seq = self.seq.saturating_add(1);
        let rec = self.outbox.ack(op_id, next_seq)?;
        self.commit(vec![Patch::OpUpsert(Box::new(rec))])
    }

    /// Records a failure for an outbox operation (either re-queueing if
    /// `retryable`, or finalizing as failed).
    pub fn fail_op(&mut self, op_id: &str, error: String, retryable: bool) -> Option<Delta> {
        let rec = self.outbox.fail(op_id, error, retryable)?;
        self.commit(vec![Patch::OpUpsert(Box::new(rec))])
    }

    /// Pure sans-IO handler for one [`ClientMsg`], returning the [`ServerMsg`]s
    /// to send back to that client plus an optional broadcast [`Delta`].
    pub fn handle_client_msg(&mut self, msg: ClientMsg, now_ms: u64) -> (Vec<ServerMsg>, Option<Delta>) {
        match msg {
            ClientMsg::Subscribe { cursor, filter } => match self.since(cursor, &filter) {
                CatchUp::UpToDate { seq } => (vec![ServerMsg::UpToDate { seq }], None),
                CatchUp::Snapshot { seq, state } => (vec![ServerMsg::Snapshot { seq, state }], None),
                CatchUp::Deltas { deltas, .. } => (deltas.into_iter().map(ServerMsg::Delta).collect(), None),
            },
            ClientMsg::Dispatch { op_id, mutation } => {
                let (state, delta) = self.dispatch(op_id.clone(), mutation, now_ms);
                let reply = ServerMsg::Ack {
                    op_id,
                    seq: self.seq,
                    state,
                };
                (vec![reply], delta)
            }
            ClientMsg::Ping { ts_ms } => (vec![ServerMsg::Pong { ts_ms }], None),
        }
    }
}
