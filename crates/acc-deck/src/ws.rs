//! WebSocket bridge speaking `acc_sync::protocol::{ClientMsg, ServerMsg}`
//! directly over `/ws`.

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::sync::broadcast::error::RecvError;

use acc_sync::{ClientMsg, Delta, Mutation, ServerMsg, SubscriptionFilter};

use crate::AppState;

pub async fn handle_socket(socket: WebSocket, state: AppState) {
    let (mut sender, mut receiver) = socket.split();
    let mut delta_rx = state.sync.subscribe();
    let mut filter = SubscriptionFilter::default();
    let mut subscribed = false;

    loop {
        tokio::select! {
            incoming = receiver.next() => {
                let Some(Ok(msg)) = incoming else {
                    break;
                };
                match msg {
                    Message::Text(text) => {
                        let parsed: Result<ClientMsg, _> = serde_json::from_str(&text);
                        match parsed {
                            Ok(client_msg) => {
                                let gate_resolution = match &client_msg {
                                    ClientMsg::Dispatch {
                                        mutation:
                                            Mutation::ResolveGate {
                                                run_id,
                                                task_id,
                                                approved,
                                                feedback,
                                            },
                                        ..
                                    } => Some((
                                        run_id.clone(),
                                        task_id.clone(),
                                        *approved,
                                        feedback.clone(),
                                    )),
                                    _ => None,
                                };
                                let is_dispatch = matches!(client_msg, ClientMsg::Dispatch { .. });
                                if let ClientMsg::Subscribe { filter: f, .. } = &client_msg {
                                    filter = f.clone();
                                    subscribed = true;
                                }

                                let replies = state.sync.handle_client_msg(client_msg).await;

                                if let Some((run_id, task_id, approved, feedback)) = gate_resolution {
                                    state
                                        .flows
                                        .resolve_gate(&run_id, &task_id, approved, feedback)
                                        .await;
                                }
                                if is_dispatch {
                                    state.outbox_notify.notify_one();
                                }

                                for reply in replies {
                                    if send_server_msg(&mut sender, &reply).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(e) => {
                                let err = ServerMsg::Error {
                                    message: format!("invalid ClientMsg JSON: {e}"),
                                };
                                if send_server_msg(&mut sender, &err).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Message::Ping(payload) => {
                        if sender.send(Message::Pong(payload)).await.is_err() {
                            return;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            delta = delta_rx.recv(), if subscribed => {
                match delta {
                    Ok(d) => {
                        let filtered_patches: Vec<_> = d
                            .patches
                            .into_iter()
                            .filter(|p| filter.matches_patch(p))
                            .collect();
                        if !filtered_patches.is_empty() {
                            let msg = ServerMsg::Delta(Delta {
                                seq: d.seq,
                                patches: filtered_patches,
                            });
                            if send_server_msg(&mut sender, &msg).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        // Broadcast channel lagged — send a fresh filtered snapshot.
                        let snap = {
                            let store = state.sync.store().read().await;
                            ServerMsg::Snapshot {
                                seq: store.seq(),
                                state: filter.filter_state(store.state()),
                            }
                        };
                        if send_server_msg(&mut sender, &snap).await.is_err() {
                            return;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }
}

async fn send_server_msg(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    msg: &ServerMsg,
) -> Result<(), ()> {
    let text = serde_json::to_string(msg).map_err(|_| ())?;
    sender.send(Message::Text(text.into())).await.map_err(|_| ())
}
