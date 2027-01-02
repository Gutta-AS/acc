//! Pure sans-IO tests for `acc-sync` (runs with default features on all platforms).

use std::collections::{BTreeMap, HashSet};

use acc_core::Harness;
use acc_core::detached::{Listing, Status};
use acc_core::event::{ItemKind, ItemStatus};
use acc_core::item::ItemDetail;
use acc_core::session::{LaunchRequest, Permission, Session};
use acc_core::state::BlockKind;
use acc_core::transcript::Item;
use acc_flow::{Action, FlowEngine, Node, Workflow};
use acc_sync::ingest::{
    ingest_flow_engine, ingest_flow_gate_open, ingest_flow_gate_resolve, ingest_listings,
    ingest_session_full, ingest_session_updates,
};
use acc_sync::{
    AttentionItem, CatchUp, ClientMsg, Cursor, HostConnection, HostRecord, Mutation, OpState, Patch,
    ServerMsg, SessionSummary, SubscriptionFilter, SyncSnapshot, SyncStore,
};
use serde_json::Value;

fn sample_host(id: &str) -> HostRecord {
    HostRecord {
        id: id.into(),
        label: id.into(),
        dest: format!("{id}.local"),
        connection: HostConnection::Connected,
        harnesses: Vec::new(),
        accounts: Vec::new(),
        last_sync_ms: Some(1000),
    }
}

fn sample_summary(host_id: &str, id: &str) -> SessionSummary {
    SessionSummary {
        host_id: host_id.into(),
        id: id.into(),
        harness: Harness::Claude,
        cwd: "/work/repo".into(),
        model: Some("claude-opus-4-6".into()),
        title: None,
        worktree: None,
        account: None,
        labels: BTreeMap::new(),
        detached_status: Status::Alive { pid: 42, size: 128 },
        offset: 128,
        modified_secs: Some(1_700_000_000),
    }
}

fn sample_item(id: &str, text: &str) -> Item {
    Item {
        id: id.into(),
        kind: ItemKind::AgentMessage,
        status: ItemStatus::Running,
        text: text.into(),
        detail: ItemDetail::Text,
        native: Value::Null,
        parent: None,
        seq: 1,
        started_at_ms: Some(100),
        completed_at_ms: None,
        images: Vec::new(),
        log_offset: Some(10),
        approval: None,
    }
}

#[test]
fn incremental_deltas_keep_client_mirror_identical_and_fallback_on_eviction() {
    // Small journal of 3 revisions to exercise both incremental catch-up and snapshot fallback.
    let mut hub = SyncStore::new(3);
    let mut mirror = SyncStore::default();

    let d1 = hub.commit(vec![Patch::HostUpsert(sample_host("mac"))]).unwrap();
    mirror.apply_remote_delta(&d1);

    let d2 = hub
        .commit(vec![
            Patch::SessionUpsert(Box::new(sample_summary("mac", "s1"))),
            Patch::ItemUpsert {
                host_id: "mac".into(),
                session_id: "s1".into(),
                item: Box::new(sample_item("m1", "Hello")),
            },
        ])
        .unwrap();
    mirror.apply_remote_delta(&d2);

    let d3 = hub
        .commit(vec![Patch::ItemAppendDelta {
            host_id: "mac".into(),
            session_id: "s1".into(),
            item_id: "m1".into(),
            delta: ", world!".into(),
        }])
        .unwrap();
    mirror.apply_remote_delta(&d3);

    assert_eq!(hub.state(), mirror.state());
    assert_eq!(
        mirror.state().session("mac", "s1").unwrap().items[0].text,
        "Hello, world!"
    );

    // Client at cursor 1 is still inside journal window (revisions 1, 2, 3) -> gets deltas 2 and 3.
    let CatchUp::Deltas { seq, deltas } = hub.since(Cursor(1), &SubscriptionFilter::default()) else {
        panic!("expected incremental deltas");
    };
    assert_eq!(seq, 3);
    assert_eq!(deltas.len(), 2);

    // Commit 2 more revisions so revision 1 and 2 are evicted (journal holds 3, 4, 5).
    hub.commit(vec![Patch::SessionTitle {
        host_id: "mac".into(),
        session_id: "s1".into(),
        title: "Refactor".into(),
    }]);
    hub.commit(vec![Patch::SessionTitle {
        host_id: "mac".into(),
        session_id: "s1".into(),
        title: "Refactor v2".into(),
    }]);

    // Cursor 1 fell behind journal -> automatic Snapshot fallback!
    let CatchUp::Snapshot { seq, state } = hub.since(Cursor(1), &SubscriptionFilter::default()) else {
        panic!("expected snapshot fallback after journal eviction");
    };
    assert_eq!(seq, 5);
    assert_eq!(
        state.session("mac", "s1").unwrap().summary.title.as_deref(),
        Some("Refactor v2")
    );
}

#[test]
fn subscription_filter_isolates_hosts_and_drops_item_deltas_for_sidebar() {
    let mut store = SyncStore::default();
    store.commit(vec![
        Patch::HostUpsert(sample_host("mac")),
        Patch::HostUpsert(sample_host("linux")),
        Patch::SessionUpsert(Box::new(sample_summary("mac", "s-mac"))),
        Patch::SessionUpsert(Box::new(sample_summary("linux", "s-linux"))),
        Patch::ItemUpsert {
            host_id: "mac".into(),
            session_id: "s-mac".into(),
            item: Box::new(sample_item("m1", "hi")),
        },
    ]);
    let cursor_after_init = store.cursor();

    store.commit(vec![Patch::ItemAppendDelta {
        host_id: "mac".into(),
        session_id: "s-mac".into(),
        item_id: "m1".into(),
        delta: " streaming...".into(),
    }]);
    store.commit(vec![Patch::SessionTitle {
        host_id: "linux".into(),
        session_id: "s-linux".into(),
        title: "Linux task".into(),
    }]);

    // Sidebar filter for `mac` only, summary_only (no item deltas):
    let filter = SubscriptionFilter {
        host_ids: Some(vec!["mac".into()]),
        session_ids: None,
        include_items: false,
    };
    // Initial snapshot has only `mac`, and `items` is empty.
    let CatchUp::Snapshot { state, .. } = store.since(Cursor(0), &filter) else {
        panic!("expected snapshot");
    };
    assert_eq!(state.hosts.len(), 1);
    assert!(state.hosts.contains_key("mac"));
    assert!(state.session("mac", "s-mac").unwrap().items.is_empty());

    // Since cursor_after_init, neither `mac`'s item delta nor `linux`'s title matches -> UpToDate!
    assert_eq!(
        store.since(cursor_after_init, &filter),
        CatchUp::UpToDate { seq: store.seq() }
    );
}

#[test]
fn outbox_deduplicates_op_ids_and_optimistically_clears_attention_inbox() {
    let mut store = SyncStore::default();
    store.commit(vec![
        Patch::HostUpsert(sample_host("mac")),
        Patch::SessionUpsert(Box::new(sample_summary("mac", "s1"))),
        Patch::PermissionUpsert {
            host_id: "mac".into(),
            session_id: "s1".into(),
            permission: Box::new(Permission {
                request_id: "req-1".into(),
                item_id: None,
                kind: BlockKind::Permission,
                title: "Run cargo test".into(),
                detail: Some(ItemDetail::Command {
                    command: "cargo test".into(),
                    cwd: None,
                    output: String::new(),
                    exit_code: None,
                    tool: "bash".into(),
                }),
                options: Vec::new(),
                native: Value::Null,
                approval: None,
                read_only: false,
            }),
        },
    ]);

    assert_eq!(store.state().attention().len(), 1);

    // Client dispatches AnswerPermission -> optimistic PermissionResolve removes it immediately!
    let (replies, delta) = store.handle_client_msg(
        ClientMsg::Dispatch {
            op_id: "op-42".into(),
            mutation: Mutation::AnswerPermission {
                host_id: "mac".into(),
                session_id: "s1".into(),
                request_id: "req-1".into(),
                option_id: "allow".into(),
            },
        },
        1_000,
    );
    assert!(delta.is_some());
    assert!(matches!(
        replies.as_slice(),
        [ServerMsg::Ack {
            op_id,
            state: OpState::Pending,
            ..
        }] if op_id == "op-42"
    ));
    assert!(store.state().attention().is_empty());
    assert_eq!(store.ready_ops().len(), 1);

    // Re-sending the exact same op_id (e.g. after reconnect) is idempotent!
    let (dup_replies, dup_delta) = store.handle_client_msg(
        ClientMsg::Dispatch {
            op_id: "op-42".into(),
            mutation: Mutation::AnswerPermission {
                host_id: "mac".into(),
                session_id: "s1".into(),
                request_id: "req-1".into(),
                option_id: "allow".into(),
            },
        },
        1_050,
    );
    assert!(dup_delta.is_none());
    assert_eq!(store.ready_ops().len(), 1);
    assert!(matches!(
        dup_replies.as_slice(),
        [ServerMsg::Ack {
            state: OpState::Pending,
            ..
        }]
    ));

    // Mark in-flight -> retryable failure re-queues -> ack finalizes.
    store.mark_op_in_flight("op-42");
    store.fail_op("op-42", "temporary ssh drop".into(), true);
    assert_eq!(store.ready_ops().len(), 1);
    store.mark_op_in_flight("op-42");
    store.ack_op("op-42");
    assert!(store.ready_ops().is_empty());

    // Even after ack, duplicate op_id still deduplicates!
    let (post_ack_state, post_ack_delta) = store.dispatch(
        "op-42".into(),
        Mutation::RefreshHost {
            host_id: "mac".into(),
        },
        2_000,
    );
    assert!(post_ack_delta.is_none());
    assert!(matches!(post_ack_state, OpState::Acked { .. }));
}

#[test]
fn ingests_real_acc_core_session_listings_and_flow_engine_gates() {
    let mut store = SyncStore::default();
    store.commit(vec![Patch::HostUpsert(sample_host("local"))]);

    // 1. Launch a real sans-IO acc_core::session::Session and ingest its updates.
    let req = LaunchRequest {
        harness: Some(Harness::Claude),
        cwd: "/tmp/proj".into(),
        model: Some("claude-opus-4-6".into()),
        ..LaunchRequest::default()
    };
    let (mut sess, _) = Session::launch(req, "sess-1", "sync-test", 1000).unwrap();
    let _ = sess.on_launched("12345\n");

    let init_patches = ingest_session_full("local", &sess, Status::Alive { pid: 12345, size: 0 }, Some(10));
    store.commit(init_patches);
    assert!(store.state().session("local", "sess-1").is_some());

    // Feed real Claude stream-json events (system init + streamed assistant text).
    let wire = concat!(
        r#"{"type":"system","subtype":"init","session_id":"nat-1","model":"claude-opus-4-6"}"#,
        "\n",
        r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","role":"assistant","content":[]}}}"#,
        "\n",
        r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}"#,
        "\n",
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi "}}}"#,
        "\n",
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"there!"}}}"#,
        "\n",
    );
    let updates = sess.feed(wire.as_bytes(), 1100);
    let live_patches = ingest_session_updates(
        "local",
        &sess,
        &updates,
        Status::Alive {
            pid: 12345,
            size: sess.offset(),
        },
    );
    assert!(
        live_patches
            .iter()
            .any(|p| matches!(p, Patch::ItemAppendDelta { .. })),
        "expected incremental ItemAppendDelta patch"
    );
    store.commit(live_patches);

    let synced = store.state().session("local", "sess-1").unwrap();
    assert!(
        synced.items.iter().any(|i| i.text.contains("Hi there!")),
        "synced items: {:?}",
        synced.items
    );

    // 2. Listing reconciliation removes deleted sessions.
    let known: HashSet<String> = ["sess-1".into(), "sess-gone".into()].into_iter().collect();
    let list_patches = ingest_listings(
        "local",
        &known,
        &[Listing {
            id: "sess-1".into(),
            status: Status::Alive {
                pid: 12345,
                size: sess.offset(),
            },
            modified: Some(20),
            spec_json: Some(sess.spec().to_json()),
        }],
    );
    assert!(list_patches.iter().any(|p| matches!(
        p,
        Patch::SessionRemove { session_id, .. } if session_id == "sess-gone"
    )));

    // 3. Ingest a real acc_flow::FlowEngine paused at a Gate -> shows up in global attention()!
    let wf = Workflow::builder("deploy").root(Node::gate("confirm", "Ship v1?"));
    let mut engine = FlowEngine::new("flow-1", wf, BTreeMap::new()).unwrap();
    let actions = engine.poll();
    let Action::AwaitGate(gate) = &actions[0] else {
        panic!("expected gate");
    };
    store.commit(vec![
        ingest_flow_engine("local", "/tmp/proj", &engine, Vec::new(), 1200),
        ingest_flow_gate_open("flow-1", gate, 1200),
    ]);
    assert!(matches!(
        store.state().attention().as_slice(),
        [AttentionItem::Gate { run_id, .. }] if run_id == "flow-1"
    ));

    store.commit(vec![ingest_flow_gate_resolve("flow-1", &gate.task_id)]);
    assert!(store.state().attention().is_empty());
}

#[test]
fn snapshot_roundtrips_json_and_rejects_bad_version() {
    let mut store = SyncStore::default();
    store.commit(vec![Patch::HostUpsert(sample_host("h1"))]);

    let snap = store.snapshot();
    let json = serde_json::to_string(&snap).unwrap();
    let parsed: SyncSnapshot = serde_json::from_str(&json).unwrap();
    let restored = SyncStore::restore(parsed, 64).unwrap();
    assert_eq!(restored.seq(), store.seq());
    assert_eq!(restored.state(), store.state());

    let bad = SyncSnapshot { version: 999, ..snap };
    assert!(SyncStore::restore(bad, 64).is_err());
}
