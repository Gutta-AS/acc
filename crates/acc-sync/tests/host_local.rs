//! Local host integration test for `acc_sync::host_sync::SyncEngine` over `Host::local()`.

#![cfg(all(feature = "ssh", unix))]

use std::sync::Arc;

use acc_ssh::Host;
use acc_sync::host_sync::{HostSyncConfig, SyncEngine};
use acc_sync::{
    ClientMsg, Cursor, HostConnection, Mutation, OpState, ServerMsg, SubscriptionFilter, SyncStore,
};

#[tokio::test]
async fn syncs_local_host_broadcasts_deltas_and_drains_refresh_outbox() {
    let engine = SyncEngine::new(SyncStore::default(), HostSyncConfig::default());
    let mut rx = engine.subscribe();

    engine
        .register_host("local", "Local Mac", "localhost", Arc::new(Host::local()))
        .await;

    // Run one full sync pass (probes harnesses, accounts, detached sessions).
    engine.sync_host_once("local").await.expect("sync local host");

    {
        let store = engine.store().read().await;
        let host = store.state().hosts.get("local").expect("local host record");
        assert_eq!(host.connection, HostConnection::Connected);
        assert!(host.last_sync_ms.is_some());
        assert!(!host.accounts.is_empty());
    }

    // Frontend subscribing at cursor 0 receives a full Snapshot.
    let replies = engine
        .handle_client_msg(ClientMsg::Subscribe {
            cursor: Cursor(0),
            filter: SubscriptionFilter::summary_only(),
        })
        .await;
    assert!(matches!(replies.as_slice(), [ServerMsg::Snapshot { .. }]));

    // Frontend dispatches an idempotent RefreshHost mutation -> drain_outbox executes & acks it.
    let ack = engine
        .handle_client_msg(ClientMsg::Dispatch {
            op_id: "refresh-1".into(),
            mutation: Mutation::RefreshHost {
                host_id: "local".into(),
            },
        })
        .await;
    assert!(matches!(
        ack.as_slice(),
        [ServerMsg::Ack {
            op_id,
            state: OpState::Pending,
            ..
        }] if op_id == "refresh-1"
    ));

    let emitted = engine.drain_outbox().await;
    assert!(!emitted.is_empty());

    let store = engine.store().read().await;
    assert!(matches!(
        store.state().ops.get("refresh-1").map(|o| &o.state),
        Some(OpState::Acked { .. })
    ));

    // Broadcast channel received live deltas throughout the run.
    assert!(rx.try_recv().is_ok());
}
