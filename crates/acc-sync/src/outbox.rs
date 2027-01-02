//! Idempotent client mutation outbox with `op_id` deduplication and optimistic
//! status tracking.

use std::collections::{BTreeMap, VecDeque};

use acc_core::command::Command;
use acc_core::session::LaunchRequest;
use serde::{Deserialize, Serialize};

/// Default maximum number of completed `op_id`s retained for idempotency dedup.
pub const DEFAULT_DEDUP_CAPACITY: usize = 1024;

/// A client-initiated mutation targeting a host, session, or workflow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Mutation {
    /// Launch a new detached session on `host_id`.
    LaunchSession {
        host_id: String,
        session_id: String,
        request: Box<LaunchRequest>,
    },
    /// Send a canonical [`Command`] to a running session.
    SendCommand {
        host_id: String,
        session_id: String,
        command: Box<Command>,
    },
    /// Answer a pending permission or question request.
    AnswerPermission {
        host_id: String,
        session_id: String,
        request_id: String,
        option_id: String,
    },
    /// Stop (SIGTERM) a running session on `host_id`.
    StopSession { host_id: String, session_id: String },
    /// Remove a stopped session directory from `host_id`.
    RemoveSession { host_id: String, session_id: String },
    /// Revive an interrupted or exited session under the same id.
    ReviveSession { host_id: String, session_id: String },
    /// Approve or reject an `acc-flow` gate checkpoint.
    ResolveGate {
        run_id: String,
        task_id: String,
        approved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
    /// Trigger an immediate probe + session/account refresh on `host_id`.
    RefreshHost { host_id: String },
}

impl Mutation {
    /// Returns the `host_id` targeted by this mutation, if any.
    pub fn host_id(&self) -> Option<&str> {
        match self {
            Mutation::LaunchSession { host_id, .. }
            | Mutation::SendCommand { host_id, .. }
            | Mutation::AnswerPermission { host_id, .. }
            | Mutation::StopSession { host_id, .. }
            | Mutation::RemoveSession { host_id, .. }
            | Mutation::ReviveSession { host_id, .. }
            | Mutation::RefreshHost { host_id } => Some(host_id),
            Mutation::ResolveGate { .. } => None,
        }
    }
}

/// Lifecycle state of an enqueued client mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OpState {
    /// Queued locally; awaiting dispatch to the host.
    Pending,
    /// Dispatched to the host; awaiting acknowledgment.
    InFlight,
    /// Committed on the host at sync revision `seq`.
    Acked { seq: u64 },
    /// Failed on the host.
    Failed { error: String, retryable: bool },
}

/// Tracked operation record stored in both [`Outbox`] and [`crate::SyncState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpRecord {
    pub op_id: String,
    pub mutation: Mutation,
    pub state: OpState,
    pub created_at_ms: u64,
    pub attempts: u32,
}

/// Result of attempting to enqueue an operation by `op_id`.
#[derive(Debug, Clone, PartialEq)]
pub enum EnqueueOutcome {
    /// Fresh operation queued for execution.
    Accepted(OpRecord),
    /// Operation with this `op_id` was already seen; returns its current state
    /// without re-executing (idempotent retry protection).
    Duplicate(OpState),
}

/// Sans-IO idempotent mutation queue.
#[derive(Debug, Clone)]
pub struct Outbox {
    records: BTreeMap<String, OpRecord>,
    order: VecDeque<String>,
    completed: BTreeMap<String, OpState>,
    completed_order: VecDeque<String>,
    dedup_capacity: usize,
}

impl Default for Outbox {
    fn default() -> Self {
        Self::new(DEFAULT_DEDUP_CAPACITY)
    }
}

impl Outbox {
    pub fn new(dedup_capacity: usize) -> Self {
        Self {
            records: BTreeMap::new(),
            order: VecDeque::new(),
            completed: BTreeMap::new(),
            completed_order: VecDeque::new(),
            dedup_capacity: dedup_capacity.max(1),
        }
    }

    /// Enqueues `mutation` under `op_id`. Duplicate `op_id`s are ignored and
    /// return [`EnqueueOutcome::Duplicate`] with the known [`OpState`].
    pub fn enqueue(&mut self, op_id: String, mutation: Mutation, created_at_ms: u64) -> EnqueueOutcome {
        if let Some(existing) = self.records.get(&op_id) {
            return EnqueueOutcome::Duplicate(existing.state.clone());
        }
        if let Some(done) = self.completed.get(&op_id) {
            return EnqueueOutcome::Duplicate(done.clone());
        }
        let rec = OpRecord {
            op_id: op_id.clone(),
            mutation,
            state: OpState::Pending,
            created_at_ms,
            attempts: 0,
        };
        self.records.insert(op_id.clone(), rec.clone());
        self.order.push_back(op_id);
        EnqueueOutcome::Accepted(rec)
    }

    /// Returns all currently pending operations (in FIFO order) ready to dispatch.
    pub fn ready(&self) -> Vec<OpRecord> {
        self.order
            .iter()
            .filter_map(|id| self.records.get(id))
            .filter(|r| r.state == OpState::Pending)
            .cloned()
            .collect()
    }

    /// Marks `op_id` as in-flight and increments its attempt counter.
    pub fn mark_in_flight(&mut self, op_id: &str) -> Option<OpRecord> {
        let rec = self.records.get_mut(op_id)?;
        rec.state = OpState::InFlight;
        rec.attempts = rec.attempts.saturating_add(1);
        Some(rec.clone())
    }

    /// Marks `op_id` as acknowledged at revision `seq` and moves it into the
    /// bounded dedup cache.
    pub fn ack(&mut self, op_id: &str, seq: u64) -> Option<OpRecord> {
        let mut rec = self.records.remove(op_id)?;
        self.order.retain(|id| id != op_id);
        let st = OpState::Acked { seq };
        rec.state = st.clone();
        self.remember_completed(op_id.to_owned(), st);
        Some(rec)
    }

    /// Marks `op_id` as failed. If `retryable`, resets it to `Pending` so a
    /// subsequent drain retries it; otherwise moves it to the completed cache.
    pub fn fail(&mut self, op_id: &str, error: String, retryable: bool) -> Option<OpRecord> {
        if retryable {
            let rec = self.records.get_mut(op_id)?;
            rec.state = OpState::Pending;
            let mut reported = rec.clone();
            reported.state = OpState::Failed {
                error,
                retryable: true,
            };
            return Some(reported);
        }
        let mut rec = self.records.remove(op_id)?;
        self.order.retain(|id| id != op_id);
        let st = OpState::Failed {
            error,
            retryable: false,
        };
        rec.state = st.clone();
        self.remember_completed(op_id.to_owned(), st);
        Some(rec)
    }

    /// Number of unfinished operations (pending or in-flight).
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    fn remember_completed(&mut self, op_id: String, state: OpState) {
        self.completed.insert(op_id.clone(), state);
        self.completed_order.push_back(op_id);
        while self.completed_order.len() > self.dedup_capacity {
            if let Some(evicted) = self.completed_order.pop_front() {
                self.completed.remove(&evicted);
            }
        }
    }
}
