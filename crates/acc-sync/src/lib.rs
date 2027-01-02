//! Local-first reactive state & delta-sync engine for ACC frontends.
//!
//! `acc-sync` sits aside `acc-core`, `acc-flow`, and `acc-accounts` as a
//! single-responsibility sync brick following the LEGO rule:
//!
//! - **Sans-IO core (default features, zero I/O, WASM/FFI/Node-ready):**
//!   - [`state`]: normalized [`SyncState`] (`hosts`, `sessions`, `flows`, `ops`)
//!     and global [`AttentionItem`] inbox (open permissions + flow gates).
//!   - [`patch`]: fine-grained [`Patch`] operations (including O(delta)
//!     [`Patch::ItemAppendDelta`]) and deterministic [`apply_patch`].
//!   - [`outbox`]: idempotent client [`Mutation`] queue with `op_id`
//!     deduplication and optimistic state transitions.
//!   - [`protocol`]: wire-agnostic [`ClientMsg`] / [`ServerMsg`] frames,
//!     [`Cursor`], [`Delta`], [`CatchUp`], and [`SubscriptionFilter`].
//!   - [`store`]: [`SyncStore`] combining state, bounded delta journal,
//!     snapshot/restore, and outbox.
//!   - [`ingest`]: pure bridges folding `acc-core`, `acc-flow`, and
//!     `acc-accounts` outputs into minimal [`Patch`] batches.
//! - **Async multi-host driver (feature `ssh`):**
//!   - [`host_sync`]: [`SyncEngine`] multiplexing 1..N `acc_ssh::Host`s over
//!     `fan_in_script`, broadcasting real-time [`Delta`]s to subscribers, and
//!     draining [`Outbox`] mutations to target hosts.

pub mod error;
#[cfg(feature = "ssh")]
pub mod host_sync;
pub mod ingest;
pub mod outbox;
pub mod patch;
pub mod protocol;
pub mod state;
pub mod store;

pub use error::{Result, SyncError};
pub use outbox::{DEFAULT_DEDUP_CAPACITY, EnqueueOutcome, Mutation, OpRecord, OpState, Outbox};
pub use patch::{Patch, apply_patch};
pub use protocol::{CatchUp, ClientMsg, Cursor, Delta, ServerMsg, SubscriptionFilter};
pub use state::{
    AttentionItem, FlowRecord, HostConnection, HostRecord, PendingGate, SYNC_SNAPSHOT_VERSION, SessionRecord,
    SessionSummary, SyncSnapshot, SyncState, session_key,
};
pub use store::{DEFAULT_JOURNAL_CAPACITY, SyncStore};
