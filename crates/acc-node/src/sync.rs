//! Sans-IO reactive sync store (`acc_sync`) for Node servers, matching
//! `acc-ffi` and `acc-wasm`'s `AccSyncStore` surface.

use acc_sync::{ClientMsg, DEFAULT_JOURNAL_CAPACITY, Mutation, Patch, ServerMsg, SyncSnapshot, SyncStore};
use napi::bindgen_prelude::*;
use napi_derive::napi;
use serde_json::Value;

use crate::{from_js, invalid, to_js};

fn ms(v: f64) -> u64 {
    if v.is_finite() && v >= 0.0 { v as u64 } else { 0 }
}

/// Local-first reactive sync store mirroring hosts, sessions, transcripts,
/// `acc-flow` runs, attention inbox items, and optimistic outbox mutations.
#[napi]
pub struct AccSyncStore {
    inner: SyncStore,
}

impl Default for AccSyncStore {
    fn default() -> Self {
        Self::new()
    }
}

#[napi]
impl AccSyncStore {
    #[napi(constructor)]
    pub fn new() -> Self {
        Self {
            inner: SyncStore::new(DEFAULT_JOURNAL_CAPACITY),
        }
    }

    #[napi(factory, ts_args_type = "snapshot: SyncSnapshot")]
    pub fn restore(snapshot: Value) -> Result<Self> {
        let snap: SyncSnapshot = from_js(snapshot, "sync snapshot")?;
        let inner = SyncStore::restore(snap, DEFAULT_JOURNAL_CAPACITY).map_err(invalid)?;
        Ok(Self { inner })
    }

    #[napi]
    pub fn seq(&self) -> f64 {
        self.inner.seq() as f64
    }

    #[napi(ts_return_type = "SyncState")]
    pub fn state(&self) -> Result<Value> {
        to_js(self.inner.state())
    }

    #[napi(ts_return_type = "SyncSnapshot")]
    pub fn snapshot(&self) -> Result<Value> {
        to_js(&self.inner.snapshot())
    }

    #[napi(ts_return_type = "AttentionItem[]")]
    pub fn attention(&self) -> Result<Value> {
        to_js(&self.inner.state().attention())
    }

    #[napi(ts_return_type = "Record<string, number>")]
    pub fn session_offsets(&self, host_id: String) -> Result<Value> {
        to_js(&self.inner.state().session_offsets(&host_id))
    }

    #[napi(ts_args_type = "patches: SyncPatch[]")]
    pub fn apply_patches(&mut self, patches: Value) -> Result<f64> {
        let patches: Vec<Patch> = from_js(patches, "patches")?;
        let _ = self.inner.commit(patches);
        Ok(self.inner.seq() as f64)
    }

    #[napi(ts_args_type = "msg: SyncServerMsg")]
    pub fn apply_server_msg(&mut self, msg: Value) -> Result<f64> {
        let msg: ServerMsg = from_js(msg, "server message")?;
        let _ = self.inner.apply_server_msg(&msg);
        Ok(self.inner.seq() as f64)
    }

    #[napi(
        ts_args_type = "opId: string, mutation: SyncMutation, nowMs: number",
        ts_return_type = "SyncClientMsg"
    )]
    pub fn enqueue_mutation(&mut self, op_id: String, mutation: Value, now_ms: f64) -> Result<Value> {
        let mutation: Mutation = from_js(mutation, "mutation")?;
        let _ = self.inner.dispatch(op_id.clone(), mutation.clone(), ms(now_ms));
        to_js(&ClientMsg::Dispatch { op_id, mutation })
    }

    #[napi(
        ts_args_type = "msg: SyncClientMsg, nowMs: number",
        ts_return_type = "SyncServerMsg[]"
    )]
    pub fn handle_client_msg(&mut self, msg: Value, now_ms: f64) -> Result<Value> {
        let msg: ClientMsg = from_js(msg, "client message")?;
        let (replies, _) = self.inner.handle_client_msg(msg, ms(now_ms));
        to_js(&replies)
    }
}
