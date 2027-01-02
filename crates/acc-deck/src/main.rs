//! `acc-deck`: single-binary interactive 3-tab web showcase of `acc-core`,
//! `acc-ssh`, `acc-accounts`, `acc-flow`, and `acc-sync`.

mod arena;
mod flows;
mod ws;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use acc_core::Harness;
use acc_ssh::{AgentSocket, Auth, Host, HostKeyCheck, SshConfig};
use acc_sync::SyncStore;
use acc_sync::host_sync::{HostSyncConfig, SyncEngine};
use axum::extract::{Path, State, WebSocketUpgrade};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use serde::Serialize;
use tokio::sync::{Notify, watch};

use arena::{ArenaManager, PickRaceRequest, StartRaceRequest};
use flows::{FlowManager, FlowPresetInfo, StartFlowRequest};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_CSS: &str = include_str!("../web/app.css");
const APP_JS: &str = include_str!("../web/app.js");

#[derive(Debug, Parser)]
#[command(
    name = "acc-deck",
    version,
    about = "Interactive 3-tab web control plane showcasing acc-sync, acc-flow, acc-ssh, and blind Arena races"
)]
struct Args {
    /// Address and port to bind the HTTP/WebSocket server on.
    #[arg(long, default_value = "127.0.0.1:7501")]
    bind: SocketAddr,
    /// Default working directory used when launching sessions, flows, or races.
    #[arg(long)]
    cwd: Option<String>,
    /// Optional SSH host(s) (`user@host[:port]`, uses ssh-agent; repeatable).
    #[arg(long = "ssh", value_name = "USER@HOST[:PORT]")]
    ssh_hosts: Vec<String>,
    /// Do not register the local machine (`Host::local()`).
    #[arg(long)]
    no_local: bool,
}

#[derive(Debug, Clone)]
pub struct AppState {
    pub sync: SyncEngine,
    pub flows: FlowManager,
    pub arena: ArenaManager,
    pub default_cwd: String,
    pub outbox_notify: Arc<Notify>,
}

#[derive(Debug, Serialize)]
struct HarnessMeta {
    slug: &'static str,
    id: &'static str,
    display_name: &'static str,
    native_acp: bool,
}

#[derive(Debug, Serialize)]
struct MetaResponse {
    default_cwd: String,
    harnesses: Vec<HarnessMeta>,
    flow_presets: Vec<FlowPresetInfo>,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let default_cwd = args.cwd.unwrap_or_else(|| {
        std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_owned())
    });

    let sync = SyncEngine::new(SyncStore::default(), HostSyncConfig::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    if !args.no_local {
        sync.register_host("local", "Local Machine", "localhost", Arc::new(Host::local()))
            .await;
        let sync_c = sync.clone();
        let rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let _ = sync_c.watch_host("local", rx).await;
        });
    }

    for (idx, spec) in args.ssh_hosts.iter().enumerate() {
        match connect_ssh(spec).await {
            Ok((id, label, dest, host)) => {
                sync.register_host(id.clone(), label, dest, host).await;
                let sync_c = sync.clone();
                let rx = shutdown_rx.clone();
                tokio::spawn(async move {
                    let _ = sync_c.watch_host(&id, rx).await;
                });
            }
            Err(e) => eprintln!("acc-deck: skipping --ssh {spec} (#{idx}): {e}"),
        }
    }

    let outbox_notify = Arc::new(Notify::new());
    {
        let sync_c = sync.clone();
        let notify_c = outbox_notify.clone();
        let mut rx = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = notify_c.notified() => {
                        let _ = sync_c.drain_outbox().await;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {
                        let _ = sync_c.drain_outbox().await;
                    }
                    _ = rx.changed() => {
                        if *rx.borrow() { break; }
                    }
                }
            }
        });
    }

    let state = AppState {
        sync,
        flows: FlowManager::new(),
        arena: ArenaManager::new(),
        default_cwd: default_cwd.clone(),
        outbox_notify,
    };

    let app = Router::new()
        .route("/", get(serve_index))
        .route("/app.css", get(serve_css))
        .route("/app.js", get(serve_js))
        .route("/ws", get(ws_upgrade))
        .route("/api/meta", get(api_meta))
        .route("/api/flows/run", post(api_flow_run))
        .route("/api/races", get(api_races_list))
        .route("/api/races/run", post(api_race_run))
        .route("/api/races/{id}/reveal", post(api_race_reveal))
        .route("/api/races/{id}/pick", post(api_race_pick))
        .with_state(state);

    let listener = match tokio::net::TcpListener::bind(args.bind).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("acc-deck: failed to bind {}: {e}", args.bind);
            std::process::exit(1);
        }
    };

    eprintln!("acc-deck listening on http://{}", args.bind);
    eprintln!("  default cwd: {default_cwd}");
    eprintln!("  WebSocket:   ws://{}/ws", args.bind);

    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = shutdown_tx.send(true);
    });
    if let Err(e) = server.await {
        eprintln!("acc-deck server error: {e}");
    }
}

async fn connect_ssh(spec: &str) -> Result<(String, String, String, Arc<Host>), String> {
    let (user, host_port) = spec
        .split_once('@')
        .ok_or_else(|| "expected user@host[:port]".to_owned())?;
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (
            h.to_owned(),
            p.parse::<u16>().map_err(|_| format!("invalid port {p:?}"))?,
        ),
        None => (host_port.to_owned(), 22),
    };
    let id: String = host
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let cfg = SshConfig {
        host: host.clone(),
        port,
        user: user.to_owned(),
        auth: Auth::Agent(AgentSocket::Env),
        host_key: HostKeyCheck::AcceptAny,
        connect_timeout: Duration::from_secs(10),
        keepalive_interval: Duration::from_secs(15),
        keepalive_max: 3,
        proxy: None,
    };
    let connected = Host::new(cfg);
    connected.connect().await.map_err(|e| e.to_string())?;
    Ok((id, host, spec.to_owned(), Arc::new(connected)))
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn serve_css() -> Response {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], APP_CSS).into_response()
}

async fn serve_js() -> Response {
    (
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        APP_JS,
    )
        .into_response()
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| ws::handle_socket(socket, state))
}

async fn api_meta(State(state): State<AppState>) -> Json<MetaResponse> {
    let harnesses = Harness::ALL
        .into_iter()
        .map(|h| HarnessMeta {
            slug: h.slug(),
            id: h.id(),
            display_name: h.display_name(),
            native_acp: h.native_acp(),
        })
        .collect();
    Json(MetaResponse {
        default_cwd: state.default_cwd,
        harnesses,
        flow_presets: FlowManager::presets(),
    })
}

async fn api_flow_run(
    State(state): State<AppState>,
    Json(req): Json<StartFlowRequest>,
) -> Result<Json<flows::StartFlowResponse>, (StatusCode, String)> {
    state
        .flows
        .start(state.sync.clone(), &state.default_cwd, req)
        .await
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))
}

async fn api_races_list(State(state): State<AppState>) -> Json<Vec<serde_json::Value>> {
    Json(state.arena.list().await)
}

async fn api_race_run(
    State(state): State<AppState>,
    Json(req): Json<StartRaceRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .arena
        .start(state.sync.clone(), &state.default_cwd, req)
        .await
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))
}

async fn api_race_reveal(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .arena
        .reveal(&id)
        .await
        .map(Json)
        .map_err(|e| (StatusCode::NOT_FOUND, e))
}

async fn api_race_pick(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PickRaceRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .arena
        .pick(&state.sync, &id, req)
        .await
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))
}
