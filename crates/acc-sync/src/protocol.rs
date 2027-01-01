//! Wire-agnostic JSON/NDJSON sync protocol (`ClientMsg` / `ServerMsg`),
//! monotonic [`Cursor`], [`Delta`] frames, and [`SubscriptionFilter`].

use serde::{Deserialize, Serialize};

use crate::outbox::{Mutation, OpState};
use crate::patch::Patch;
use crate::state::SyncState;

/// Monotonic client sync cursor (`0` requests an initial snapshot).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cursor(pub u64);

/// One committed revision containing all atomic [`Patch`]es for `seq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    pub seq: u64,
    pub patches: Vec<Patch>,
}

fn default_true() -> bool {
    true
}

/// Optional view filter restricting which hosts, sessions, and payloads a
/// subscriber receives in snapshots and incremental deltas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionFilter {
    /// Restrict to specific hosts (`None` = all hosts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_ids: Option<Vec<String>>,
    /// Restrict session patches/records to specific session ids (`None` = all).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ids: Option<Vec<String>>,
    /// Include transcript items and streaming item deltas (`false` for
    /// lightweight sidebar / inbox views).
    #[serde(default = "default_true")]
    pub include_items: bool,
}

impl Default for SubscriptionFilter {
    fn default() -> Self {
        Self {
            host_ids: None,
            session_ids: None,
            include_items: true,
        }
    }
}

impl SubscriptionFilter {
    /// Lightweight filter for sidebar / attention-inbox views (no item text deltas).
    pub fn summary_only() -> Self {
        Self {
            include_items: false,
            ..Self::default()
        }
    }

    /// Returns `true` if `patch` should be delivered to a subscriber with this filter.
    pub fn matches_patch(&self, patch: &Patch) -> bool {
        if !self.include_items && patch.is_item_patch() {
            return false;
        }
        if let Some(hosts) = &self.host_ids
            && let Some(hid) = patch.host_id()
            && !hosts.iter().any(|h| h == hid)
        {
            return false;
        }
        if let Some(sessions) = &self.session_ids
            && let Some(sid) = patch.session_id()
            && !sessions.iter().any(|s| s == sid)
        {
            return false;
        }
        true
    }

    /// Produces a filtered projection of `state` for initial or fallback snapshots.
    pub fn filter_state(&self, state: &SyncState) -> SyncState {
        let mut out = SyncState::default();
        for (id, host) in &state.hosts {
            if self.host_ids.as_ref().is_none_or(|hs| hs.iter().any(|h| h == id)) {
                out.hosts.insert(id.clone(), host.clone());
            }
        }
        for (key, sess) in &state.sessions {
            let host_ok = self
                .host_ids
                .as_ref()
                .is_none_or(|hs| hs.iter().any(|h| h == &sess.summary.host_id));
            let sess_ok = self
                .session_ids
                .as_ref()
                .is_none_or(|ss| ss.iter().any(|s| s == &sess.summary.id));
            if host_ok && sess_ok {
                let mut cloned = sess.clone();
                if !self.include_items {
                    cloned.items.clear();
                }
                out.sessions.insert(key.clone(), cloned);
            }
        }
        for (id, flow) in &state.flows {
            if self
                .host_ids
                .as_ref()
                .is_none_or(|hs| hs.iter().any(|h| h == &flow.host_id))
            {
                out.flows.insert(id.clone(), flow.clone());
            }
        }
        for (id, op) in &state.ops {
            let host_ok = match (&self.host_ids, op.mutation.host_id()) {
                (Some(hs), Some(hid)) => hs.iter().any(|h| h == hid),
                _ => true,
            };
            if host_ok {
                out.ops.insert(id.clone(), op.clone());
            }
        }
        out
    }
}

/// Result of [`crate::SyncStore::since`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CatchUp {
    /// Client cursor is already at the latest revision.
    UpToDate { seq: u64 },
    /// Client must replace its local state with this filtered snapshot.
    Snapshot { seq: u64, state: SyncState },
    /// Client can apply these incremental deltas in order to reach `seq`.
    Deltas { seq: u64, deltas: Vec<Delta> },
}

/// Message sent from a frontend client to the sync engine (in-process, FFI,
/// WASM, or WebSocket/SSE).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Subscribe or catch up from `cursor` with an optional view `filter`.
    Subscribe {
        #[serde(default)]
        cursor: Cursor,
        #[serde(default)]
        filter: SubscriptionFilter,
    },
    /// Dispatch an idempotent client mutation under `op_id`.
    Dispatch { op_id: String, mutation: Mutation },
    /// Keepalive ping echoed back as [`ServerMsg::Pong`].
    Ping { ts_ms: u64 },
}

/// Message sent from the sync engine to a frontend client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    /// Full (or filtered) initial/fallback state snapshot at `seq`.
    Snapshot { seq: u64, state: SyncState },
    /// Incremental revision delta.
    Delta(Delta),
    /// Subscriber cursor is already up to date at `seq`.
    UpToDate { seq: u64 },
    /// Acknowledgment of a [`ClientMsg::Dispatch`].
    Ack { op_id: String, seq: u64, state: OpState },
    /// Keepalive reply.
    Pong { ts_ms: u64 },
    /// Protocol or server-side error.
    Error { message: String },
}
