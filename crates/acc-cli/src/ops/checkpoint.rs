//! `acc checkpoint`: list, diff, restore, and prune per-turn working-tree checkpoints.

use std::process::ExitCode;

use acc_core::checkpoint;
use acc_core::detached::SessionDir;
use acc_core::session::SessionSpec;
use clap::{Args, Subcommand};

use crate::host::{HostArgs, Target};

#[derive(Debug, Clone, Args)]
pub struct CheckpointArgs {
    #[command(subcommand)]
    pub command: CheckpointCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum CheckpointCmd {
    /// List checkpoints recorded for a session.
    List {
        session_id: String,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Show git diff between two checkpoints (or from a checkpoint to the current working tree).
    Diff {
        session_id: String,
        from: u32,
        to: Option<u32>,
        /// Override working directory (defaults to spec.json cwd).
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Rewind working-tree files to checkpoint `seq` (creates a pre-rewind checkpoint first).
    Restore {
        session_id: String,
        seq: u32,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Keep only the last `keep` checkpoints (0 removes all refs).
    Prune {
        session_id: String,
        #[arg(long, default_value_t = checkpoint::KEEP)]
        keep: u32,
        #[arg(long)]
        cwd: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
}

fn session_spec_cwd(target: &Target, id: &str, override_cwd: Option<&str>) -> Result<String, String> {
    if let Some(c) = override_cwd {
        return target.resolve_cwd(c);
    }
    let listed = target
        .block_on(acc_ssh::list(target.host()))
        .map_err(|e| e.to_string())?;
    listed
        .into_iter()
        .find(|l| l.id == id)
        .and_then(|l| l.spec_json)
        .and_then(|j| SessionSpec::from_json(&j))
        .map(|s| s.cwd)
        .ok_or_else(|| format!("cannot determine cwd for session {id:?}; pass --cwd"))
}

pub fn run_checkpoint(args: CheckpointArgs) -> Result<ExitCode, String> {
    match args.command {
        CheckpointCmd::List {
            session_id,
            json,
            host,
        } => {
            let dir =
                SessionDir::new(&session_id).ok_or_else(|| format!("invalid session id {session_id:?}"))?;
            let target = Target::connect(&host)?;
            let out = target.exec_ok(&checkpoint::list_script(&dir), b"")?;
            let cps = checkpoint::parse_checkpoints(&out.stdout_str());
            if json {
                println!("{}", serde_json::to_string_pretty(&cps).unwrap_or_default());
                return Ok(ExitCode::SUCCESS);
            }
            if cps.is_empty() {
                println!("no checkpoints for {session_id}");
                return Ok(ExitCode::SUCCESS);
            }
            for c in cps {
                println!(
                    "#{:<4} {:<11} {:<7} offset={:<8} commit={} skipped={}",
                    c.seq,
                    format!("{:?}", c.kind).to_lowercase(),
                    format!("{:?}", c.source).to_lowercase(),
                    c.log_offset,
                    &c.commit[..c.commit.len().min(10)],
                    c.skipped,
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        CheckpointCmd::Diff {
            session_id,
            from,
            to,
            cwd,
            json,
            host,
        } => {
            let dir =
                SessionDir::new(&session_id).ok_or_else(|| format!("invalid session id {session_id:?}"))?;
            let target = Target::connect(&host)?;
            let cwd = session_spec_cwd(&target, &session_id, cwd.as_deref())?;
            let out = target.exec_ok(&checkpoint::diff_script(&dir, &cwd, from, to), b"")?;
            let diff = out.stdout_str();
            if json {
                let parsed = acc_core::item::parse_unified(&diff, "");
                println!("{}", serde_json::to_string_pretty(&parsed).unwrap_or_default());
            } else {
                print!("{diff}");
            }
            Ok(ExitCode::SUCCESS)
        }
        CheckpointCmd::Restore {
            session_id,
            seq,
            cwd,
            json,
            host,
        } => {
            let dir =
                SessionDir::new(&session_id).ok_or_else(|| format!("invalid session id {session_id:?}"))?;
            let target = Target::connect(&host)?;
            let cwd = session_spec_cwd(&target, &session_id, cwd.as_deref())?;
            let out = target.exec_raw(&checkpoint::restore_script(&dir, &cwd, seq), b"")?;
            if out.code == Some(checkpoint::EXIT_BUSY) {
                return Err("cannot restore while a turn is running".into());
            }
            if out.code == Some(checkpoint::EXIT_NO_CHECKPOINT) {
                return Err(format!("checkpoint #{seq} not found"));
            }
            let out = out.ok().map_err(|e| e.to_string())?;
            let summary = checkpoint::parse_restore(&out.stdout_str());
            if json {
                println!("{}", serde_json::to_string_pretty(&summary).unwrap_or_default());
            } else if let Some(s) = summary {
                println!(
                    "restored #{seq}: {} changed, {} created, {} deleted (undo with #{}{})",
                    s.changed,
                    s.created,
                    s.deleted,
                    s.pre_rewind,
                    if s.head_moved {
                        format!("; HEAD moved {} commit(s)", s.commits_since)
                    } else {
                        String::new()
                    }
                );
            } else {
                print!("{}", out.stdout_str());
            }
            Ok(ExitCode::SUCCESS)
        }
        CheckpointCmd::Prune {
            session_id,
            keep,
            cwd,
            host,
        } => {
            let dir =
                SessionDir::new(&session_id).ok_or_else(|| format!("invalid session id {session_id:?}"))?;
            let target = Target::connect(&host)?;
            let cwd = session_spec_cwd(&target, &session_id, cwd.as_deref())?;
            target.exec_ok(&checkpoint::prune_script(&dir, &cwd, keep), b"")?;
            println!("pruned checkpoints for {session_id} (kept {keep})");
            Ok(ExitCode::SUCCESS)
        }
    }
}
