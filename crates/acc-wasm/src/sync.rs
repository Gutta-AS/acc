//! Sans-IO reactive sync store (`acc_sync`) for browsers and Node via wasm-bindgen.
//!
//! Exports the exact same [`AccSyncStore`] surface as `acc-ffi` (enforced by
//! `tests/parity.rs`), returning and accepting plain JS objects shaped like
//! `acc-sync`'s serde types.

use acc_sync::{ClientMsg, DEFAULT_JOURNAL_CAPACITY, Mutation, Patch, ServerMsg, SyncSnapshot, SyncStore};
use wasm_bindgen::prelude::*;

use crate::{arg, error, js, ms, num};

/// Local-first reactive sync store mirroring hosts, sessions, transcripts,
/// `acc-flow` runs, attention inbox items, and optimistic outbox mutations.
#[wasm_bindgen]
#[derive(Debug)]
pub struct AccSyncStore {
    inner: SyncStore,
}

impl Default for AccSyncStore {
    fn default() -> Self {
        Self::new()
    }
}

#[wasm_bindgen]
impl AccSyncStore {
    /// Creates an empty sync store with the default patch journal capacity.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            inner: SyncStore::new(DEFAULT_JOURNAL_CAPACITY),
        }
    }

    /// Restores a store from a previously saved `SyncSnapshot` object.
    pub fn restore(snapshot: JsValue) -> Result<AccSyncStore, JsValue> {
        let snap: SyncSnapshot = arg(snapshot, "sync snapshot")?;
        let store = SyncStore::restore(snap, DEFAULT_JOURNAL_CAPACITY)
            .map_err(|e| error("InvalidArgument", &e.to_string()))?;
        Ok(Self { inner: store })
    }

    /// Current monotonic revision number (`0` before any patches or snapshots).
    pub fn seq(&self) -> f64 {
        num(self.inner.seq())
    }

    /// Current normalized `SyncState` as a plain JS object.
    pub fn state(&self) -> JsValue {
        js(self.inner.state())
    }

    /// Portable `SyncSnapshot` as a plain JS object (for IndexedDB / localStorage).
    pub fn snapshot(&self) -> JsValue {
        js(&self.inner.snapshot())
    }

    /// Derived `AttentionItem[]` inbox (pending permissions + flow gates).
    pub fn attention(&self) -> JsValue {
        js(&self.inner.state().attention())
    }

    /// Last synced byte offsets per session id for `host_id`.
    #[wasm_bindgen(js_name = sessionOffsets)]
    pub fn session_offsets(&self, host_id: &str) -> JsValue {
        js(&self.inner.state().session_offsets(host_id))
    }

    /// Commits an array of `Patch` objects locally and returns the new `seq`.
    #[wasm_bindgen(js_name = applyPatches)]
    pub fn apply_patches(&mut self, patches: JsValue) -> Result<f64, JsValue> {
        let patches: Vec<Patch> = arg(patches, "patches")?;
        let _ = self.inner.commit(patches);
        Ok(num(self.inner.seq()))
    }

    /// Applies one `ServerMsg` (`snapshot`, `delta`, `up_to_date`, `ack`,
    /// `pong`, `error`) onto this mirror and returns the resulting `seq`.
    #[wasm_bindgen(js_name = applyServerMsg)]
    pub fn apply_server_msg(&mut self, msg: JsValue) -> Result<f64, JsValue> {
        let msg: ServerMsg = arg(msg, "server message")?;
        let _ = self.inner.apply_server_msg(&msg);
        Ok(num(self.inner.seq()))
    }

    /// Enqueues an optimistic `Mutation` under idempotent `op_id` and returns
    /// the ready-to-send `ClientMsg::Dispatch` object.
    #[wasm_bindgen(js_name = enqueueMutation)]
    pub fn enqueue_mutation(
        &mut self,
        op_id: String,
        mutation: JsValue,
        now_ms: f64,
    ) -> Result<JsValue, JsValue> {
        let mutation: Mutation = arg(mutation, "mutation")?;
        let _ = self.inner.dispatch(op_id.clone(), mutation.clone(), ms(now_ms));
        Ok(js(&ClientMsg::Dispatch { op_id, mutation }))
    }

    /// Handles an incoming `ClientMsg` (`subscribe`, `dispatch`, `ping`) and
    /// returns the array of `ServerMsg` replies.
    #[wasm_bindgen(js_name = handleClientMsg)]
    pub fn handle_client_msg(&mut self, msg: JsValue, now_ms: f64) -> Result<JsValue, JsValue> {
        let msg: ClientMsg = arg(msg, "client message")?;
        let (replies, _) = self.inner.handle_client_msg(msg, ms(now_ms));
        Ok(js(&replies))
    }
}
