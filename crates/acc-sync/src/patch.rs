//! Fine-grained incremental state patches applied identically on hub and client.

use acc_accounts::status::LoginStatus;
use acc_core::detached::Status;
use acc_core::event::{ItemId, Quota, Usage};
use acc_core::harness::Availability;
use acc_core::progress::Progress;
use acc_core::session::Permission;
use acc_core::state::SessionState;
use acc_core::transcript::Item;
use serde::{Deserialize, Serialize};

use crate::outbox::OpRecord;
use crate::state::{
    FlowRecord, HostConnection, HostRecord, PendingGate, SessionRecord, SessionSummary, SyncState,
    session_key,
};

/// One atomic state mutation emitted by [`crate::SyncStore`] and applied by frontends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Patch {
    /// Insert or replace a host record.
    HostUpsert(HostRecord),
    /// Update a host's connectivity state and optional sync timestamp.
    HostConnection {
        host_id: String,
        connection: HostConnection,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_ms: Option<u64>,
    },
    /// Replace the installed harness list probed on a host.
    HostHarnesses {
        host_id: String,
        harnesses: Vec<Availability>,
    },
    /// Replace the sign-in account status list on a host.
    HostAccounts {
        host_id: String,
        accounts: Vec<LoginStatus>,
    },
    /// Remove a host and all sessions belonging to it.
    HostRemove { host_id: String },

    /// Insert a new session or update its summary metadata without disturbing items.
    SessionUpsert(Box<SessionSummary>),
    /// Update detached process status, byte offset, and modified timestamp.
    SessionStatus {
        host_id: String,
        session_id: String,
        detached_status: Status,
        offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        modified_secs: Option<u64>,
    },
    /// Update a session's merged [`SessionState`].
    SessionState {
        host_id: String,
        session_id: String,
        state: Option<SessionState>,
    },
    /// Update a session's folded [`Progress`] (plan, goal, activity).
    SessionProgress {
        host_id: String,
        session_id: String,
        progress: Box<Progress>,
    },
    /// Update a session's cumulative [`Usage`].
    SessionUsage {
        host_id: String,
        session_id: String,
        usage: Usage,
    },
    /// Update a session's latest [`Quota`].
    SessionQuota {
        host_id: String,
        session_id: String,
        quota: Option<Quota>,
    },
    /// Update a session's display title.
    SessionTitle {
        host_id: String,
        session_id: String,
        title: String,
    },
    /// Update a session's active model name.
    SessionModel {
        host_id: String,
        session_id: String,
        model: Option<String>,
    },
    /// Remove a session from synced state.
    SessionRemove { host_id: String, session_id: String },

    /// Insert or replace a single transcript item (started, updated, or completed).
    ItemUpsert {
        host_id: String,
        session_id: String,
        item: Box<Item>,
    },
    /// Append streamed text to an existing transcript item in O(delta).
    ItemAppendDelta {
        host_id: String,
        session_id: String,
        item_id: ItemId,
        delta: String,
    },

    /// Add or update a pending permission request on a session.
    PermissionUpsert {
        host_id: String,
        session_id: String,
        permission: Box<Permission>,
    },
    /// Resolve (remove) a pending permission request on a session.
    PermissionResolve {
        host_id: String,
        session_id: String,
        request_id: String,
    },

    /// Insert or update an `acc-flow` run record.
    FlowUpsert(Box<FlowRecord>),
    /// Record an open gate checkpoint on a flow run.
    FlowGateOpen { run_id: String, gate: PendingGate },
    /// Resolve (remove) a pending gate on a flow run.
    FlowGateResolve { run_id: String, task_id: String },
    /// Remove a flow run record.
    FlowRemove { run_id: String },

    /// Insert or update an outbox client operation's status.
    OpUpsert(Box<OpRecord>),
    /// Prune a completed outbox operation from state.
    OpRemove { op_id: String },
}

impl Patch {
    /// Returns the `host_id` targeted by this patch, if scoped to one host.
    pub fn host_id(&self) -> Option<&str> {
        match self {
            Patch::HostUpsert(h) => Some(&h.id),
            Patch::HostConnection { host_id, .. }
            | Patch::HostHarnesses { host_id, .. }
            | Patch::HostAccounts { host_id, .. }
            | Patch::HostRemove { host_id }
            | Patch::SessionStatus { host_id, .. }
            | Patch::SessionState { host_id, .. }
            | Patch::SessionProgress { host_id, .. }
            | Patch::SessionUsage { host_id, .. }
            | Patch::SessionQuota { host_id, .. }
            | Patch::SessionTitle { host_id, .. }
            | Patch::SessionModel { host_id, .. }
            | Patch::SessionRemove { host_id, .. }
            | Patch::ItemUpsert { host_id, .. }
            | Patch::ItemAppendDelta { host_id, .. }
            | Patch::PermissionUpsert { host_id, .. }
            | Patch::PermissionResolve { host_id, .. } => Some(host_id),
            Patch::SessionUpsert(s) => Some(&s.host_id),
            Patch::FlowUpsert(f) => Some(&f.host_id),
            Patch::OpUpsert(op) => op.mutation.host_id(),
            Patch::FlowGateOpen { .. }
            | Patch::FlowGateResolve { .. }
            | Patch::FlowRemove { .. }
            | Patch::OpRemove { .. } => None,
        }
    }

    /// Returns the `session_id` targeted by this patch, if scoped to one session.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Patch::SessionUpsert(s) => Some(&s.id),
            Patch::SessionStatus { session_id, .. }
            | Patch::SessionState { session_id, .. }
            | Patch::SessionProgress { session_id, .. }
            | Patch::SessionUsage { session_id, .. }
            | Patch::SessionQuota { session_id, .. }
            | Patch::SessionTitle { session_id, .. }
            | Patch::SessionModel { session_id, .. }
            | Patch::SessionRemove { session_id, .. }
            | Patch::ItemUpsert { session_id, .. }
            | Patch::ItemAppendDelta { session_id, .. }
            | Patch::PermissionUpsert { session_id, .. }
            | Patch::PermissionResolve { session_id, .. } => Some(session_id),
            _ => None,
        }
    }

    /// Whether this patch mutates transcript item payloads.
    pub fn is_item_patch(&self) -> bool {
        matches!(self, Patch::ItemUpsert { .. } | Patch::ItemAppendDelta { .. })
    }
}

/// Applies one [`Patch`] deterministically to `state`.
///
/// Both the central [`crate::SyncStore`] and every frontend client apply the
/// exact same function so local mirrors stay bit-for-bit consistent.
pub fn apply_patch(state: &mut SyncState, patch: &Patch) {
    match patch {
        Patch::HostUpsert(host) => {
            state.hosts.insert(host.id.clone(), host.clone());
        }
        Patch::HostConnection {
            host_id,
            connection,
            at_ms,
        } => {
            if let Some(h) = state.hosts.get_mut(host_id) {
                h.connection = connection.clone();
                if let Some(ts) = at_ms {
                    h.last_sync_ms = Some(*ts);
                }
            }
        }
        Patch::HostHarnesses { host_id, harnesses } => {
            if let Some(h) = state.hosts.get_mut(host_id) {
                h.harnesses.clone_from(harnesses);
            }
        }
        Patch::HostAccounts { host_id, accounts } => {
            if let Some(h) = state.hosts.get_mut(host_id) {
                h.accounts.clone_from(accounts);
            }
        }
        Patch::HostRemove { host_id } => {
            state.hosts.remove(host_id);
            state.sessions.retain(|_, s| s.summary.host_id != *host_id);
            state.flows.retain(|_, f| f.host_id != *host_id);
        }

        Patch::SessionUpsert(summary) => {
            let key = session_key(&summary.host_id, &summary.id);
            match state.sessions.get_mut(&key) {
                Some(existing) => existing.summary = (**summary).clone(),
                None => {
                    state
                        .sessions
                        .insert(key, SessionRecord::from_summary((**summary).clone()));
                }
            }
        }
        Patch::SessionStatus {
            host_id,
            session_id,
            detached_status,
            offset,
            modified_secs,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id) {
                s.summary.detached_status = *detached_status;
                s.summary.offset = *offset;
                if modified_secs.is_some() {
                    s.summary.modified_secs = *modified_secs;
                }
            }
        }
        Patch::SessionState {
            host_id,
            session_id,
            state: next,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id) {
                s.state = next.clone();
            }
        }
        Patch::SessionProgress {
            host_id,
            session_id,
            progress,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id) {
                s.progress = (**progress).clone();
            }
        }
        Patch::SessionUsage {
            host_id,
            session_id,
            usage,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id) {
                s.usage = usage.clone();
            }
        }
        Patch::SessionQuota {
            host_id,
            session_id,
            quota,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id) {
                s.quota = quota.clone();
            }
        }
        Patch::SessionTitle {
            host_id,
            session_id,
            title,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id) {
                s.summary.title = Some(title.clone());
            }
        }
        Patch::SessionModel {
            host_id,
            session_id,
            model,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id) {
                s.summary.model = model.clone();
            }
        }
        Patch::SessionRemove { host_id, session_id } => {
            state.sessions.remove(&session_key(host_id, session_id));
        }

        Patch::ItemUpsert {
            host_id,
            session_id,
            item,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id) {
                if let Some(slot) = s.items.iter_mut().find(|i| i.id == item.id) {
                    *slot = (**item).clone();
                } else {
                    s.items.push((**item).clone());
                }
            }
        }
        Patch::ItemAppendDelta {
            host_id,
            session_id,
            item_id,
            delta,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id)
                && let Some(slot) = s.items.iter_mut().find(|i| i.id == *item_id)
            {
                slot.text.push_str(delta);
            }
        }

        Patch::PermissionUpsert {
            host_id,
            session_id,
            permission,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id) {
                if let Some(slot) = s
                    .permissions
                    .iter_mut()
                    .find(|p| p.request_id == permission.request_id)
                {
                    *slot = (**permission).clone();
                } else {
                    s.permissions.push((**permission).clone());
                }
            }
        }
        Patch::PermissionResolve {
            host_id,
            session_id,
            request_id,
        } => {
            if let Some(s) = state.session_mut(host_id, session_id) {
                s.permissions.retain(|p| p.request_id != *request_id);
            }
        }

        Patch::FlowUpsert(flow) => {
            state.flows.insert(flow.run_id.clone(), (**flow).clone());
        }
        Patch::FlowGateOpen { run_id, gate } => {
            if let Some(f) = state.flows.get_mut(run_id) {
                if let Some(slot) = f.pending_gates.iter_mut().find(|g| g.task_id == gate.task_id) {
                    *slot = gate.clone();
                } else {
                    f.pending_gates.push(gate.clone());
                }
            }
        }
        Patch::FlowGateResolve { run_id, task_id } => {
            if let Some(f) = state.flows.get_mut(run_id) {
                f.pending_gates.retain(|g| g.task_id != *task_id);
            }
        }
        Patch::FlowRemove { run_id } => {
            state.flows.remove(run_id);
        }

        Patch::OpUpsert(op) => {
            state.ops.insert(op.op_id.clone(), (**op).clone());
        }
        Patch::OpRemove { op_id } => {
            state.ops.remove(op_id);
        }
    }
}
