//! `acc watch`: start host-side detached event watchers and read `events.ndjson`.

use std::process::ExitCode;

use acc_core::detached::SessionDir;
use acc_core::session::SessionSpec;
use acc_core::watch::{self, Hook};
use clap::{Args, Subcommand};

use crate::host::{HostArgs, Target, parse_harness};

#[derive(Debug, Clone, Args)]
pub struct WatchArgs {
    #[command(subcommand)]
    pub command: WatchCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum WatchCmd {
    /// Start (or replace) a detached host-side event watcher for a running session.
    Start {
        session_id: String,
        /// Override harness (defaults to spec.json).
        #[arg(long)]
        harness: Option<String>,
        /// Shell command hook run for each host event (event JSON on stdin, ACC_SESSION/ACC_STATE set).
        #[arg(long)]
        command: Option<String>,
        /// Webhook URL POSTed with each host event JSON.
        #[arg(long)]
        webhook: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Read host events recorded in `events.ndjson`.
    Events {
        session_id: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
}

pub fn run_watch(args: WatchArgs) -> Result<ExitCode, String> {
    match args.command {
        WatchCmd::Start {
            session_id,
            harness,
            command,
            webhook,
            host,
        } => {
            let hook = match (command, webhook) {
                (Some(_), Some(_)) => return Err("pass either --command or --webhook, not both".into()),
                (Some(cmd), None) => Some(Hook::Command { command: cmd }),
                (None, Some(url)) => Some(Hook::Webhook { url }),
                (None, None) => None,
            };
            let dir =
                SessionDir::new(&session_id).ok_or_else(|| format!("invalid session id {session_id:?}"))?;
            let target = Target::connect(&host)?;
            let h = match harness {
                Some(h) => parse_harness(&h)?,
                None => target
                    .block_on(acc_ssh::list(target.host()))
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .find(|l| l.id == session_id)
                    .and_then(|l| l.spec_json)
                    .and_then(|j| SessionSpec::from_json(&j))
                    .map(|s| s.harness)
                    .ok_or_else(|| format!("cannot determine harness for {session_id:?}; pass --harness"))?,
            };
            let script = watch::watch_script(&dir, h, hook.as_ref());
            target.exec_ok(&script, b"")?;
            println!("watching {session_id}");
            Ok(ExitCode::SUCCESS)
        }
        WatchCmd::Events {
            session_id,
            offset,
            json,
            host,
        } => {
            let dir =
                SessionDir::new(&session_id).ok_or_else(|| format!("invalid session id {session_id:?}"))?;
            let target = Target::connect(&host)?;
            let out = target.exec_ok(&watch::events_script(&dir, offset), b"")?;
            let events = watch::parse_events(&out.stdout_str());
            if json {
                println!("{}", serde_json::to_string_pretty(&events).unwrap_or_default());
                return Ok(ExitCode::SUCCESS);
            }
            for e in events {
                let det = e.detail.as_deref().unwrap_or("");
                println!(
                    "{} {:<8} offset={:<8} {det}",
                    e.at,
                    format!("{:?}", e.state).to_lowercase(),
                    e.offset
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}
