//! Sans-IO reactive sync store (`acc_sync`) exposed to Swift and Kotlin via UniFFI.
//!
//! State, snapshots, patches, mutations, and wire frames (`ClientMsg` / `ServerMsg`)
//! cross the FFI boundary as canonical JSON matching `acc-sync`'s serde shapes so
//! Swift (`Codable`) and Kotlin (`kotlinx.serialization`) share the exact Rust
//! reducer without duplicating patch application logic.

use std::sync::{Arc, Mutex, MutexGuard};

use acc_sync::{ClientMsg, DEFAULT_JOURNAL_CAPACITY, Mutation, Patch, ServerMsg, SyncSnapshot, SyncStore};

use crate::AccError;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn parse_json<T: for<'de> serde::Deserialize<'de>>(json: &str, what: &str) -> Result<T, AccError> {
    serde_json::from_str(json).map_err(|e| AccError::InvalidArgument {
        reason: format!("invalid {what}: {e}"),
    })
}

fn to_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

/// Local-first reactive sync store mirroring hosts, sessions, transcripts,
/// `acc-flow` runs, attention inbox items, and optimistic outbox mutations.
#[derive(Debug, uniffi::Object)]
pub struct AccSyncStore {
    inner: Mutex<SyncStore>,
}

#[uniffi::export]
impl AccSyncStore {
    /// Creates an empty sync store with the default patch journal capacity.
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(SyncStore::new(DEFAULT_JOURNAL_CAPACITY)),
        })
    }

    /// Restores a store from a previously saved `SyncSnapshot` JSON string.
    #[uniffi::constructor]
    pub fn restore(snapshot_json: String) -> Result<Arc<Self>, AccError> {
        let snap: SyncSnapshot = parse_json(&snapshot_json, "sync snapshot")?;
        let store =
            SyncStore::restore(snap, DEFAULT_JOURNAL_CAPACITY).map_err(|e| AccError::InvalidArgument {
                reason: e.to_string(),
            })?;
        Ok(Arc::new(Self {
            inner: Mutex::new(store),
        }))
    }

    /// Current monotonic revision number (`0` before any patches or snapshots).
    pub fn seq(&self) -> u64 {
        lock(&self.inner).seq()
    }

    /// Current normalized `SyncState` serialized as JSON.
    pub fn state(&self) -> String {
        to_json(lock(&self.inner).state())
    }

    /// Portable `SyncSnapshot` serialized as JSON (for offline persistence).
    pub fn snapshot(&self) -> String {
        to_json(&lock(&self.inner).snapshot())
    }

    /// Derived `AttentionItem[]` inbox (pending permissions + flow gates) as JSON.
    pub fn attention(&self) -> String {
        to_json(&lock(&self.inner).state().attention())
    }

    /// Last synced byte offsets per session id for `host_id` as a JSON object.
    pub fn session_offsets(&self, host_id: String) -> String {
        to_json(&lock(&self.inner).state().session_offsets(&host_id))
    }

    /// Commits a JSON array of `Patch`es locally and returns the new `seq`.
    pub fn apply_patches(&self, patches_json: String) -> Result<u64, AccError> {
        let patches: Vec<Patch> = parse_json(&patches_json, "patches")?;
        let mut store = lock(&self.inner);
        let _ = store.commit(patches);
        Ok(store.seq())
    }

    /// Applies one `ServerMsg` JSON frame (`snapshot`, `delta`, `up_to_date`,
    /// `ack`, `pong`, `error`) onto this mirror and returns the resulting `seq`.
    pub fn apply_server_msg(&self, msg_json: String) -> Result<u64, AccError> {
        let msg: ServerMsg = parse_json(&msg_json, "server message")?;
        let mut store = lock(&self.inner);
        let _ = store.apply_server_msg(&msg);
        Ok(store.seq())
    }

    /// Enqueues an optimistic `Mutation` under idempotent `op_id` and returns
    /// the ready-to-send `ClientMsg::Dispatch` JSON frame.
    pub fn enqueue_mutation(
        &self,
        op_id: String,
        mutation_json: String,
        now_ms: u64,
    ) -> Result<String, AccError> {
        let mutation: Mutation = parse_json(&mutation_json, "mutation")?;
        let mut store = lock(&self.inner);
        let _ = store.dispatch(op_id.clone(), mutation.clone(), now_ms);
        Ok(to_json(&ClientMsg::Dispatch { op_id, mutation }))
    }

    /// Handles an incoming `ClientMsg` JSON frame (`subscribe`, `dispatch`,
    /// `ping`) and returns the JSON array of `ServerMsg` replies.
    pub fn handle_client_msg(&self, msg_json: String, now_ms: u64) -> Result<String, AccError> {
        let msg: ClientMsg = parse_json(&msg_json, "client message")?;
        let mut store = lock(&self.inner);
        let (replies, _) = store.handle_client_msg(msg, now_ms);
        Ok(to_json(&replies))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use acc_sync::{HostConnection, HostRecord, Patch};

    #[test]
    fn roundtrips_patches_server_msgs_mutations_and_snapshots() {
        let hub = AccSyncStore::new();
        let patches = serde_json::to_string(&vec![Patch::HostUpsert(HostRecord {
            id: "local".into(),
            label: "Local".into(),
            dest: "localhost".into(),
            connection: HostConnection::Connected,
            harnesses: Vec::new(),
            accounts: Vec::new(),
            last_sync_ms: Some(100),
        })])
        .unwrap();
        assert_eq!(hub.apply_patches(patches).unwrap(), 1);

        let sub = serde_json::to_string(&ClientMsg::Subscribe {
            cursor: acc_sync::Cursor(0),
            filter: acc_sync::SubscriptionFilter::default(),
        })
        .unwrap();
        let replies: Vec<ServerMsg> =
            serde_json::from_str(&hub.handle_client_msg(sub, 100).unwrap()).unwrap();
        assert_eq!(replies.len(), 1);

        let client = AccSyncStore::new();
        let snap_msg = serde_json::to_string(&replies[0]).unwrap();
        assert_eq!(client.apply_server_msg(snap_msg).unwrap(), 1);
        assert!(client.state().contains("\"local\""));

        let mut_json = serde_json::to_string(&Mutation::RefreshHost {
            host_id: "local".into(),
        })
        .unwrap();
        let frame = client.enqueue_mutation("op-1".into(), mut_json, 200).unwrap();
        assert!(frame.contains("\"dispatch\""));

        let restored = AccSyncStore::restore(client.snapshot()).unwrap();
        assert_eq!(restored.seq(), client.seq());
        assert_eq!(restored.state(), client.state());
    }
}
