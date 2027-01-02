//! Pure sans-IO ingesters converting `acc-core`, `acc-flow`, and `acc-accounts`
//! outputs into minimal incremental [`Patch`] batches for [`crate::SyncStore`].

use std::collections::HashSet;

use acc_accounts::status::LoginStatus;
use acc_core::Event;
use acc_core::command::OptionId;
use acc_core::detached::{Listing, Status};
use acc_core::harness::Availability;
use acc_core::session::{Session, SessionSpec, Update};
use acc_core::transcript::ItemChange;
use acc_flow::{FlowEngine, GateTask};

use crate::patch::Patch;
use crate::state::{FlowRecord, PendingGate, SessionSummary};

/// Builds a [`SessionSummary`] from a [`SessionSpec`] and detached status.
pub fn summary_from_spec(
    host_id: &str,
    spec: &SessionSpec,
    detached_status: Status,
    offset: u64,
    modified_secs: Option<u64>,
) -> SessionSummary {
    SessionSummary {
        host_id: host_id.to_owned(),
        id: spec.id.clone(),
        harness: spec.harness,
        cwd: spec.cwd.clone(),
        model: spec.model.clone(),
        title: spec.title.clone(),
        worktree: spec.worktree.clone(),
        account: spec.account.clone(),
        labels: spec.labels.clone(),
        detached_status,
        offset,
        modified_secs,
    }
}

/// Reconciles a host's `list_script()` [`Listing`]s against `known_session_ids`,
/// emitting upserts/status updates for present sessions and removals for sessions
/// deleted on the host.
pub fn ingest_listings(
    host_id: &str,
    known_session_ids: &HashSet<String>,
    listings: &[Listing],
) -> Vec<Patch> {
    let mut patches = Vec::new();
    let mut seen = HashSet::with_capacity(listings.len());

    for listing in listings {
        seen.insert(listing.id.as_str());
        if let Some(spec) = listing.spec_json.as_deref().and_then(SessionSpec::from_json) {
            let offset = listing.status.size();
            patches.push(Patch::SessionUpsert(Box::new(summary_from_spec(
                host_id,
                &spec,
                listing.status,
                offset,
                listing.modified,
            ))));
        } else if known_session_ids.contains(&listing.id) {
            patches.push(Patch::SessionStatus {
                host_id: host_id.to_owned(),
                session_id: listing.id.clone(),
                detached_status: listing.status,
                offset: listing.status.size(),
                modified_secs: listing.modified,
            });
        }
    }

    for known in known_session_ids {
        if !seen.contains(known.as_str()) {
            patches.push(Patch::SessionRemove {
                host_id: host_id.to_owned(),
                session_id: known.clone(),
            });
        }
    }

    patches
}

/// Hydrates a full [`Session`] snapshot into patches (used when first attaching
/// or after replaying a session's history from offset 0).
pub fn ingest_session_full(
    host_id: &str,
    session: &Session,
    detached_status: Status,
    modified_secs: Option<u64>,
) -> Vec<Patch> {
    let sid = session.id().to_owned();
    let mut summary = summary_from_spec(
        host_id,
        session.spec(),
        detached_status,
        session.offset(),
        modified_secs,
    );
    if let Some(model) = active_model(session) {
        summary.model = Some(model);
    }

    let mut patches = vec![
        Patch::SessionUpsert(Box::new(summary)),
        Patch::SessionState {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            state: session.state().cloned(),
        },
        Patch::SessionProgress {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            progress: Box::new(session.progress().clone()),
        },
        Patch::SessionUsage {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            usage: session.usage().clone(),
        },
        Patch::SessionQuota {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            quota: session.quota().cloned(),
        },
    ];

    for item in session.transcript().items() {
        patches.push(Patch::ItemUpsert {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            item: Box::new(item.clone()),
        });
    }
    for perm in session.permissions() {
        patches.push(Patch::PermissionUpsert {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            permission: Box::new(perm.clone()),
        });
    }
    patches
}

/// Translates a live batch of [`acc_core::session::Update`]s into minimal
/// incremental [`Patch`]es, streaming text via [`Patch::ItemAppendDelta`] and
/// coalescing state/progress/usage/quota/offset updates once per batch.
pub fn ingest_session_updates(
    host_id: &str,
    session: &Session,
    updates: &[Update],
    detached_status: Status,
) -> Vec<Patch> {
    if updates.is_empty() {
        return Vec::new();
    }

    let sid = session.id().to_owned();
    let mut patches = Vec::new();
    let mut state_dirty = false;
    let mut progress_dirty = false;
    let mut usage_dirty = false;
    let mut quota_dirty = false;
    let mut model_dirty = false;

    for u in updates {
        if let Some(change) = &u.item {
            progress_dirty = true;
            match change {
                ItemChange::Delta { id, text } => {
                    if !text.is_empty() {
                        patches.push(Patch::ItemAppendDelta {
                            host_id: host_id.to_owned(),
                            session_id: sid.clone(),
                            item_id: id.clone(),
                            delta: text.clone(),
                        });
                    }
                }
                ItemChange::Started { id } | ItemChange::Updated { id } | ItemChange::Completed { id } => {
                    if let Some(item) = session.transcript().get(id) {
                        patches.push(Patch::ItemUpsert {
                            host_id: host_id.to_owned(),
                            session_id: sid.clone(),
                            item: Box::new(item.clone()),
                        });
                    }
                }
            }
        }

        match &u.event {
            Event::StateChanged(_) | Event::Exited { .. } => {
                state_dirty = true;
                progress_dirty = true;
            }
            Event::Plan(_) | Event::PlanRemoved { .. } | Event::Goal { .. } | Event::TurnCompleted => {
                progress_dirty = true;
            }
            Event::Usage(_) => usage_dirty = true,
            Event::Quota(_) => quota_dirty = true,
            Event::TitleChanged { title } => {
                patches.push(Patch::SessionTitle {
                    host_id: host_id.to_owned(),
                    session_id: sid.clone(),
                    title: title.clone(),
                });
            }
            Event::SessionStarted { model: Some(_), .. } | Event::OptionsChanged => {
                model_dirty = true;
            }
            Event::PermissionRequested { request_id, .. } => {
                if let Some(perm) = session.permissions().iter().find(|p| p.request_id == *request_id) {
                    patches.push(Patch::PermissionUpsert {
                        host_id: host_id.to_owned(),
                        session_id: sid.clone(),
                        permission: Box::new(perm.clone()),
                    });
                }
            }
            Event::PermissionResolved { request_id } => {
                patches.push(Patch::PermissionResolve {
                    host_id: host_id.to_owned(),
                    session_id: sid.clone(),
                    request_id: request_id.clone(),
                });
            }
            _ => {}
        }
    }

    if model_dirty {
        patches.push(Patch::SessionModel {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            model: active_model(session),
        });
    }
    if state_dirty {
        patches.push(Patch::SessionState {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            state: session.state().cloned(),
        });
    }
    if progress_dirty {
        patches.push(Patch::SessionProgress {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            progress: Box::new(session.progress().clone()),
        });
    }
    if usage_dirty {
        patches.push(Patch::SessionUsage {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            usage: session.usage().clone(),
        });
    }
    if quota_dirty {
        patches.push(Patch::SessionQuota {
            host_id: host_id.to_owned(),
            session_id: sid.clone(),
            quota: session.quota().cloned(),
        });
    }

    patches.push(Patch::SessionStatus {
        host_id: host_id.to_owned(),
        session_id: sid,
        detached_status,
        offset: session.offset(),
        modified_secs: None,
    });

    patches
}

/// Converts a sans-IO [`FlowEngine`]'s current state into a [`Patch::FlowUpsert`].
pub fn ingest_flow_engine(
    host_id: &str,
    cwd: &str,
    engine: &FlowEngine,
    pending_gates: Vec<PendingGate>,
    updated_at_ms: u64,
) -> Patch {
    let traces = engine.traces();
    let mut total_cost_usd = 0.0_f64;
    let mut total_input_tokens = 0_u64;
    let mut total_output_tokens = 0_u64;
    for tr in &traces {
        if let Some(u) = tr.output.as_ref().and_then(|o| o.usage.as_ref()) {
            if let Some(c) = u.cost_usd {
                total_cost_usd += c;
            }
            if let Some(i) = u.input_tokens {
                total_input_tokens = total_input_tokens.saturating_add(i);
            }
            if let Some(o) = u.output_tokens {
                total_output_tokens = total_output_tokens.saturating_add(o);
            }
        }
    }

    Patch::FlowUpsert(Box::new(FlowRecord {
        run_id: engine.run_id().to_owned(),
        host_id: host_id.to_owned(),
        workflow_name: engine.workflow().name.clone(),
        cwd: cwd.to_owned(),
        status: engine.status(),
        error: engine.error().map(str::to_owned),
        total_cost_usd,
        total_input_tokens,
        total_output_tokens,
        traces,
        pending_gates,
        updated_at_ms,
    }))
}

/// Converts an `acc-flow` [`GateTask`] into a [`Patch::FlowGateOpen`].
pub fn ingest_flow_gate_open(run_id: &str, gate: &GateTask, opened_at_ms: u64) -> Patch {
    Patch::FlowGateOpen {
        run_id: run_id.to_owned(),
        gate: PendingGate::from_task(gate, opened_at_ms),
    }
}

/// Converts a resolved `acc-flow` gate into a [`Patch::FlowGateResolve`].
pub fn ingest_flow_gate_resolve(run_id: &str, task_id: &str) -> Patch {
    Patch::FlowGateResolve {
        run_id: run_id.to_owned(),
        task_id: task_id.to_owned(),
    }
}

/// Wraps a host harness probe result into a [`Patch::HostHarnesses`].
pub fn ingest_probe(host_id: &str, harnesses: Vec<Availability>) -> Patch {
    Patch::HostHarnesses {
        host_id: host_id.to_owned(),
        harnesses,
    }
}

/// Wraps a host account status result into a [`Patch::HostAccounts`].
pub fn ingest_accounts(host_id: &str, accounts: Vec<LoginStatus>) -> Patch {
    Patch::HostAccounts {
        host_id: host_id.to_owned(),
        accounts,
    }
}

fn active_model(session: &Session) -> Option<String> {
    session
        .options()
        .iter()
        .find(|o| o.id == OptionId::Model)
        .and_then(|o| o.current.clone())
        .or_else(|| session.spec().model.clone())
}
