//! Normalized, serializable frontend state graph maintained by [`crate::SyncStore`].
//!
//! Every map uses plain string keys (`host_id`, `session_key(host_id, session_id)`,
//! `run_id`) so the entire [`SyncState`] crosses JSON, UniFFI, WASM, and Node
//! boundaries without custom key deserializers.

use std::collections::BTreeMap;

use acc_accounts::status::LoginStatus;
use acc_core::Harness;
use acc_core::detached::Status;
use acc_core::event::{Quota, Usage};
use acc_core::harness::Availability;
use acc_core::progress::Progress;
use acc_core::session::Permission;
use acc_core::state::SessionState;
use acc_core::transcript::Item;
use acc_flow::{FlowStatus, GateTask, NodeTrace};
use serde::{Deserialize, Serialize};

use crate::outbox::OpRecord;

/// Current version of [`SyncSnapshot`].
pub const SYNC_SNAPSHOT_VERSION: u32 = 1;

/// Builds the canonical composite map key for a session on a host.
pub fn session_key(host_id: &str, session_id: &str) -> String {
    format!("{host_id}/{session_id}")
}

/// Connectivity state of a host managed by the sync engine.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HostConnection {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Reconnecting {
        attempt: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Offline {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

/// One local or SSH host visible to frontends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRecord {
    pub id: String,
    pub label: String,
    pub dest: String,
    #[serde(default)]
    pub connection: HostConnection,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harnesses: Vec<Availability>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<LoginStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_ms: Option<u64>,
}

/// Lightweight metadata header for a session (used by `SessionUpsert` patches
/// so metadata refreshes never clobber streamed transcript items).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub host_id: String,
    pub id: String,
    pub harness: Harness,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    pub detached_status: Status,
    pub offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_secs: Option<u64>,
}

/// Full synced view of one ACC detached session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub summary: SessionSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<SessionState>,
    #[serde(default)]
    pub progress: Progress,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<Quota>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Item>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<Permission>,
}

impl SessionRecord {
    pub fn from_summary(summary: SessionSummary) -> Self {
        Self {
            summary,
            state: None,
            progress: Progress::default(),
            usage: Usage::default(),
            quota: None,
            items: Vec::new(),
            permissions: Vec::new(),
        }
    }
}

/// Pending human/embedder gate inside an `acc-flow` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingGate {
    pub task_id: String,
    pub instance_id: String,
    pub step_id: String,
    pub prompt: String,
    pub opened_at_ms: u64,
}

impl PendingGate {
    pub fn from_task(task: &GateTask, opened_at_ms: u64) -> Self {
        Self {
            task_id: task.task_id.clone(),
            instance_id: task.instance_id.clone(),
            step_id: task.step_id.clone(),
            prompt: task.prompt.clone(),
            opened_at_ms,
        }
    }
}

/// Synced view of an `acc-flow` workflow run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowRecord {
    pub run_id: String,
    pub host_id: String,
    pub workflow_name: String,
    pub cwd: String,
    pub status: FlowStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub total_cost_usd: f64,
    #[serde(default)]
    pub total_input_tokens: u64,
    #[serde(default)]
    pub total_output_tokens: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub traces: Vec<NodeTrace>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_gates: Vec<PendingGate>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// Unified "needs human attention" inbox entry across every host, session, and flow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttentionItem {
    Permission {
        host_id: String,
        session_id: String,
        permission: Box<Permission>,
    },
    Gate {
        host_id: String,
        run_id: String,
        gate: PendingGate,
    },
}

/// Complete normalized state graph consumed by frontends.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SyncState {
    /// Connected/configured hosts keyed by `host_id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hosts: BTreeMap<String, HostRecord>,
    /// Sessions keyed by `session_key(host_id, session_id)`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sessions: BTreeMap<String, SessionRecord>,
    /// Workflow runs keyed by `run_id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub flows: BTreeMap<String, FlowRecord>,
    /// Tracked client mutations keyed by `op_id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ops: BTreeMap<String, OpRecord>,
}

impl SyncState {
    /// Returns a session by `(host_id, session_id)`.
    pub fn session(&self, host_id: &str, session_id: &str) -> Option<&SessionRecord> {
        self.sessions.get(&session_key(host_id, session_id))
    }

    /// Mutable lookup of a session by `(host_id, session_id)`.
    pub fn session_mut(&mut self, host_id: &str, session_id: &str) -> Option<&mut SessionRecord> {
        self.sessions.get_mut(&session_key(host_id, session_id))
    }

    /// Returns every pending permission request and flow gate across all hosts.
    pub fn attention(&self) -> Vec<AttentionItem> {
        let mut out = Vec::new();
        for sess in self.sessions.values() {
            for perm in &sess.permissions {
                out.push(AttentionItem::Permission {
                    host_id: sess.summary.host_id.clone(),
                    session_id: sess.summary.id.clone(),
                    permission: Box::new(perm.clone()),
                });
            }
        }
        for flow in self.flows.values() {
            for gate in &flow.pending_gates {
                out.push(AttentionItem::Gate {
                    host_id: flow.host_id.clone(),
                    run_id: flow.run_id.clone(),
                    gate: gate.clone(),
                });
            }
        }
        out
    }

    /// Returns the last synced byte offset for every known session on `host_id`
    /// (for resuming `fan_in_script` after a reconnect or app cold start).
    pub fn session_offsets(&self, host_id: &str) -> BTreeMap<String, u64> {
        self.sessions
            .values()
            .filter(|s| s.summary.host_id == host_id)
            .map(|s| (s.summary.id.clone(), s.summary.offset))
            .collect()
    }
}

/// Serializable full snapshot of a [`crate::SyncStore`] for offline/cold-start persistence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncSnapshot {
    pub version: u32,
    pub seq: u64,
    pub state: SyncState,
}
