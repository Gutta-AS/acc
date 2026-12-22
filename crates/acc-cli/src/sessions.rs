//! `acc sessions` (local or `--ssh`) and legacy `acc ssh-sessions`.
//!
//! Full detached session management: list, status, stop, kill, remove, prune,
//! revive, logs, send, snapshot, transcript, and tui.

use std::io::Write as _;
use std::process::ExitCode;

use acc_core::detached::{SessionDir, Status};
use acc_core::session::{Session, SessionSpec};
use acc_ssh::{Detached, Read};
use clap::{Args, Subcommand};

use crate::host::{HostArgs, Target, now_ms, tui_command};
use crate::session_rt::ManagedSession;

#[derive(Debug, Clone, Args)]
pub struct SessionsArgs {
    #[command(subcommand)]
    pub command: SessionsCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SessionsCmd {
    /// List detached sessions on the host.
    List {
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Show detailed status for one detached session.
    Status {
        id: String,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Gracefully stop (SIGTERM) one or more sessions.
    Stop {
        #[arg(required = true)]
        ids: Vec<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Force-kill (SIGTERM then SIGKILL) one or more sessions.
    Kill {
        #[arg(required = true)]
        ids: Vec<String>,
        /// Milliseconds to wait after SIGTERM before SIGKILL.
        #[arg(long, default_value_t = 3000)]
        grace_ms: u64,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Stop (if running), prune checkpoints, and delete one or more sessions.
    Remove {
        #[arg(required = true)]
        ids: Vec<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Remove all non-running sessions on the host.
    Prune {
        #[command(flatten)]
        host: HostArgs,
    },
    /// Revive an interrupted or exited session under the same id.
    Revive {
        id: String,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Read or follow the raw NDJSON log of a session.
    Logs {
        id: String,
        /// Start byte offset.
        #[arg(long, default_value_t = 0)]
        offset: u64,
        /// Follow live output until the session exits.
        #[arg(short, long)]
        follow: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Send raw bytes or a JSON Command line into a running session's stdin FIFO.
    Send {
        id: String,
        /// Raw line to send (newline appended automatically unless --raw).
        data: String,
        /// Do not append a trailing newline.
        #[arg(long)]
        raw: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Replay a session's log and emit its `Session::snapshot()` JSON.
    Snapshot {
        id: String,
        /// Write snapshot to a file instead of stdout.
        #[arg(short, long)]
        out: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Replay a session's log and print its folded `Transcript` (items & subagents).
    Transcript {
        id: String,
        /// Show only top-level items (hide subagent child items).
        #[arg(long)]
        top_level: bool,
        /// Show only subagent runs.
        #[arg(long)]
        subagents: bool,
        /// Emit full JSON instead of summary lines.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Print the shell command to open a session's harness TUI in its cwd.
    Tui {
        id: String,
        #[command(flatten)]
        host: HostArgs,
    },
}

/// Backward-compatible `acc ssh-sessions [user@]host[:port] ...`.
#[derive(Debug, Clone, Args)]
pub struct SshSessionsArgs {
    /// Remote host `[user@]host[:port]`.
    pub dest: String,
    #[arg(long, value_name = "KEY")]
    pub identity: Option<String>,
    #[arg(long)]
    pub insecure: bool,
    #[arg(long, value_name = "SHA256")]
    pub fingerprint: Vec<String>,
    #[arg(long, value_name = "HOST:PORT")]
    pub proxy: Option<String>,
    #[arg(long)]
    pub proxy_local_dns: bool,
    /// Stop one or more sessions by id.
    #[arg(long, value_name = "ID")]
    pub stop: Vec<String>,
    /// Revive one or more interrupted/exited sessions by id.
    #[arg(long, value_name = "ID")]
    pub revive: Vec<String>,
    /// Remove all non-running sessions.
    #[arg(long)]
    pub prune: bool,
    #[arg(long)]
    pub json: bool,
}

pub fn run(args: SessionsArgs) -> Result<ExitCode, String> {
    match args.command {
        SessionsCmd::List { json, host } => list(&host, json),
        SessionsCmd::Status { id, json, host } => status(&host, &id, json),
        SessionsCmd::Stop { ids, host } => stop(&host, &ids),
        SessionsCmd::Kill { ids, grace_ms, host } => kill(&host, &ids, grace_ms),
        SessionsCmd::Remove { ids, host } => remove(&host, &ids),
        SessionsCmd::Prune { host } => prune(&host),
        SessionsCmd::Revive { id, host } => revive(&host, &id),
        SessionsCmd::Logs {
            id,
            offset,
            follow,
            host,
        } => logs(&host, &id, offset, follow),
        SessionsCmd::Send { id, data, raw, host } => send(&host, &id, &data, raw),
        SessionsCmd::Snapshot { id, out, host } => snapshot(&host, &id, out.as_deref()),
        SessionsCmd::Transcript {
            id,
            top_level,
            subagents,
            json,
            host,
        } => transcript(&host, &id, top_level, subagents, json),
        SessionsCmd::Tui { id, host } => tui(&host, &id),
    }
}

pub fn run_legacy_ssh_sessions(args: SshSessionsArgs) -> Result<ExitCode, String> {
    let host_args = HostArgs {
        ssh: Some(args.dest.clone()),
        identity: args.identity,
        insecure: args.insecure,
        fingerprint: args.fingerprint,
        proxy: args.proxy,
        proxy_local_dns: args.proxy_local_dns,
        keep_env: Vec::new(),
    };
    let target = Target::connect(&host_args)?;
    for id in &args.stop {
        let d = Detached::attach(target.host().clone(), id, 0).map_err(|e| e.to_string())?;
        target.block_on(d.stop()).map_err(|e| format!("stop {id}: {e}"))?;
        println!("stopped {id}");
    }
    for id in &args.revive {
        let tag = format!("cli{}", std::process::id());
        target.block_on(ManagedSession::revive(target.host().clone(), id, &tag, None))?;
        println!("revived {id}");
    }
    let mut listed = target
        .block_on(acc_ssh::list(target.host()))
        .map_err(|e| e.to_string())?;
    if args.prune {
        listed.retain(|l| {
            if matches!(l.status, Status::Alive { .. }) {
                return true;
            }
            let removed = Detached::attach(target.host().clone(), &l.id, 0)
                .ok()
                .is_some_and(|d| target.block_on(d.remove()).is_ok());
            if removed {
                println!("removed {}", l.id);
            }
            !removed
        });
    }
    print_listings(&listed, &args.dest, args.json);
    Ok(ExitCode::SUCCESS)
}

fn list(host: &HostArgs, json: bool) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    let listed = target
        .block_on(acc_ssh::list(target.host()))
        .map_err(|e| e.to_string())?;
    print_listings(&listed, &host.display_dest(), json);
    Ok(ExitCode::SUCCESS)
}

fn print_listings(listed: &[acc_ssh::Listing], dest: &str, json: bool) {
    if json {
        println!("{}", serde_json::to_string_pretty(listed).unwrap_or_default());
        return;
    }
    if listed.is_empty() {
        println!("no detached sessions on {dest}");
        return;
    }
    for l in listed {
        let status = match l.status {
            Status::Alive { pid, .. } => format!("running (pid {pid})"),
            Status::Exited { code: Some(c), .. } => format!("exited {c}"),
            Status::Exited { code: None, .. } => "exited".to_owned(),
            Status::Interrupted { .. } => "interrupted (revive to resume)".to_owned(),
            Status::Missing => "never started".to_owned(),
        };
        let what = l
            .spec_json
            .as_deref()
            .and_then(SessionSpec::from_json)
            .map(|s| {
                let title = s
                    .title
                    .as_deref()
                    .map(|t| format!(" \"{t}\""))
                    .unwrap_or_default();
                let wt = s
                    .worktree
                    .as_deref()
                    .map(|w| format!(" [wt:{w}]"))
                    .unwrap_or_default();
                format!("{} in {}{title}{wt}", s.launch.program, s.cwd)
            })
            .unwrap_or_default();
        println!("{:<24} {status:<28} {:>9} B  {what}", l.id, l.status.size());
    }
}

fn status(host: &HostArgs, id: &str, json: bool) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    let dir = SessionDir::new(id).ok_or_else(|| format!("invalid session id {id:?}"))?;
    let out = target.exec_ok(&dir.status_script(), b"")?;
    let stdout = out.stdout_str();
    let parsed = acc_core::detached::parse_status(&stdout).unwrap_or(Status::Missing);
    let sandbox = acc_core::detached::parse_sandbox(&stdout);
    let stderr_tail = acc_core::detached::parse_stderr(&stdout);
    if json {
        let v = serde_json::json!({
            "id": id,
            "status": parsed,
            "sandbox": sandbox,
            "stderr": stderr_tail,
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    } else {
        println!("{id}: {parsed:?}");
        if let Some(sb) = sandbox {
            println!("  sandbox: {sb:?}");
        }
        if let Some(err) = stderr_tail {
            println!("  stderr: {err}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn stop(host: &HostArgs, ids: &[String]) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    for id in ids {
        let d = Detached::attach(target.host().clone(), id, 0).map_err(|e| e.to_string())?;
        target.block_on(d.stop()).map_err(|e| format!("stop {id}: {e}"))?;
        println!("stopped {id}");
    }
    Ok(ExitCode::SUCCESS)
}

fn kill(host: &HostArgs, ids: &[String], grace_ms: u64) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    for id in ids {
        let dir = SessionDir::new(id).ok_or_else(|| format!("invalid session id {id:?}"))?;
        let _ = target.exec_raw(&dir.kill_script(grace_ms), b"")?;
        println!("killed {id}");
    }
    Ok(ExitCode::SUCCESS)
}

fn remove(host: &HostArgs, ids: &[String]) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    let listed = target
        .block_on(acc_ssh::list(target.host()))
        .map_err(|e| e.to_string())?;
    for id in ids {
        // Use Session::remove_exec when spec.json is present so checkpoints get pruned too.
        if let Some(spec) = listed
            .iter()
            .find(|l| l.id == *id)
            .and_then(|l| l.spec_json.as_deref())
            .and_then(SessionSpec::from_json)
            && let Ok(session) = Session::attach(spec, "cli")
        {
            target.run_exec(&session.remove_exec())?;
            println!("removed {id}");
            continue;
        }
        let dir = SessionDir::new(id).ok_or_else(|| format!("invalid session id {id:?}"))?;
        let _ = target.exec_raw(&dir.kill_script(2_000), b"")?;
        target.exec_ok(&dir.remove_script(), b"")?;
        println!("removed {id}");
    }
    Ok(ExitCode::SUCCESS)
}

fn prune(host: &HostArgs) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    let listed = target
        .block_on(acc_ssh::list(target.host()))
        .map_err(|e| e.to_string())?;
    let mut removed = 0usize;
    for l in listed {
        if matches!(l.status, Status::Alive { .. }) {
            continue;
        }
        let ok = if let Some(spec) = l.spec_json.as_deref().and_then(SessionSpec::from_json)
            && let Ok(session) = Session::attach(spec, "cli")
        {
            target.run_exec(&session.remove_exec()).is_ok()
        } else {
            Detached::attach(target.host().clone(), &l.id, 0)
                .ok()
                .is_some_and(|d| target.block_on(d.remove()).is_ok())
        };
        if ok {
            println!("removed {}", l.id);
            removed += 1;
        }
    }
    if removed == 0 {
        println!("nothing to prune");
    }
    Ok(ExitCode::SUCCESS)
}

fn revive(host: &HostArgs, id: &str) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    let tag = format!("cli{}", std::process::id());
    let managed = target.block_on(ManagedSession::revive(target.host().clone(), id, &tag, None))?;
    println!(
        "revived {} ({} in {})",
        managed.id(),
        managed.session().harness().display_name(),
        managed.session().spec().cwd
    );
    Ok(ExitCode::SUCCESS)
}

fn logs(host: &HostArgs, id: &str, offset: u64, follow: bool) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    let dir = SessionDir::new(id).ok_or_else(|| format!("invalid session id {id:?}"))?;
    let mut stdout = std::io::stdout().lock();
    if !follow {
        let out = target.exec_ok(&dir.read_script(offset), b"")?;
        stdout.write_all(&out.stdout).map_err(|e| e.to_string())?;
        return Ok(ExitCode::SUCCESS);
    }
    let pipe = Detached::attach(target.host().clone(), id, offset).map_err(|e| e.to_string())?;
    target.block_on(async {
        while let Read::Data(bytes) = pipe.read().await.map_err(|e| e.to_string())? {
            stdout.write_all(&bytes).map_err(|e| e.to_string())?;
            stdout.flush().map_err(|e| e.to_string())?;
        }
        Ok::<(), String>(())
    })?;
    Ok(ExitCode::SUCCESS)
}

fn send(host: &HostArgs, id: &str, data: &str, raw: bool) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    let pipe = Detached::attach(target.host().clone(), id, 0).map_err(|e| e.to_string())?;
    let mut bytes = data.as_bytes().to_vec();
    if !raw && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    target
        .block_on(pipe.write(&bytes))
        .map_err(|e| format!("send to {id}: {e}"))?;
    Ok(ExitCode::SUCCESS)
}

/// Replays a session's log into `Session::attach` (without writing to the harness).
pub fn replay_session(target: &Target, id: &str) -> Result<Session, String> {
    let listed = target
        .block_on(acc_ssh::list(target.host()))
        .map_err(|e| e.to_string())?;
    let entry = listed
        .into_iter()
        .find(|l| l.id == id)
        .ok_or_else(|| format!("no session {id:?} on the host"))?;
    let spec = entry
        .spec_json
        .as_deref()
        .and_then(SessionSpec::from_json)
        .ok_or_else(|| format!("session {id:?} has no valid spec.json"))?;
    let mut session = Session::attach(spec, "cli-replay").map_err(|e| e.to_string())?;
    let status_out = target.run_exec(&session.status_exec())?;
    let _ = session.on_status(&status_out.stdout_str(), now_ms());
    let dir = SessionDir::new(id).ok_or_else(|| format!("invalid session id {id:?}"))?;
    let log = target.exec_ok(&dir.read_script(0), b"")?;
    let _ = session.feed(&log.stdout, now_ms());
    Ok(session)
}

fn snapshot(host: &HostArgs, id: &str, out_path: Option<&str>) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    let session = replay_session(&target, id)?;
    let snap = session
        .snapshot()
        .ok_or_else(|| format!("snapshot unavailable for session {id:?}"))?;
    if let Some(p) = out_path {
        std::fs::write(p, &snap).map_err(|e| format!("write {p}: {e}"))?;
        eprintln!("acc: snapshot written to {p}");
    } else {
        println!("{snap}");
    }
    Ok(ExitCode::SUCCESS)
}

fn transcript(
    host: &HostArgs,
    id: &str,
    top_level: bool,
    subagents: bool,
    json: bool,
) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    let session = replay_session(&target, id)?;
    let items: Vec<_> = if subagents {
        session.transcript().subagents().collect()
    } else if top_level {
        session.transcript().top_level().collect()
    } else {
        session.transcript().items().iter().collect()
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&items).unwrap_or_default());
        return Ok(ExitCode::SUCCESS);
    }
    for item in items {
        let indent = if item.parent.is_some() { "  " } else { "" };
        let preview = if !item.text.is_empty() {
            item.text.lines().next().unwrap_or("").to_owned()
        } else {
            format!("{:?}", item.detail)
        };
        println!(
            "{indent}[{:?} {:?}] {} {}",
            item.kind, item.status, item.id, preview
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn tui(host: &HostArgs, id: &str) -> Result<ExitCode, String> {
    let target = Target::connect(host)?;
    let listed = target
        .block_on(acc_ssh::list(target.host()))
        .map_err(|e| e.to_string())?;
    let spec = listed
        .into_iter()
        .find(|l| l.id == id)
        .and_then(|l| l.spec_json)
        .and_then(|j| SessionSpec::from_json(&j))
        .ok_or_else(|| format!("session {id:?} not found or has no spec.json"))?;
    println!("{}", tui_command(spec.harness, &spec.cwd));
    Ok(ExitCode::SUCCESS)
}
