//! `acc worktree`: create, diff, merge, and discard isolated git worktrees.

use std::process::ExitCode;

use acc_core::worktree;
use clap::{Args, Subcommand};

use crate::host::{HostArgs, Target};

#[derive(Debug, Clone, Args)]
pub struct WorktreeArgs {
    #[command(subcommand)]
    pub command: WorktreeCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum WorktreeCmd {
    /// Create (or reuse) a git worktree under ~/.acc/w/<name>.
    Add {
        cwd: String,
        name: String,
        /// Starting commit-ish (defaults to remote default branch or HEAD).
        #[arg(long)]
        base: Option<String>,
        /// Branch name (defaults to acc/<name>).
        #[arg(long)]
        branch: Option<String>,
        /// Fetch the remote before creating the worktree.
        #[arg(long)]
        fetch: bool,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Show the unified diff of a worktree since its base commit.
    Diff {
        name: String,
        /// Parse diff into structured `FileDiff` JSON (`item::parse_unified`).
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Commit worktree changes and merge/squash them into the repository's branch.
    Merge {
        name: String,
        /// Commit message.
        #[arg(short, long)]
        message: String,
        /// Squash into a single commit on the target branch.
        #[arg(long)]
        squash: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Remove a worktree and its branch.
    Discard {
        name: String,
        #[command(flatten)]
        host: HostArgs,
    },
}

pub fn run_worktree(args: WorktreeArgs) -> Result<ExitCode, String> {
    match args.command {
        WorktreeCmd::Add {
            cwd,
            name,
            base,
            branch,
            fetch,
            json,
            host,
        } => {
            if !worktree::valid_name(&name) {
                return Err(format!("invalid worktree name {name:?}"));
            }
            let target = Target::connect(&host)?;
            let cwd = target.resolve_cwd(&cwd)?;
            let script = worktree::add_script_with(&cwd, &name, base.as_deref(), branch.as_deref(), fetch);
            let out = target.exec_ok(&script, b"")?;
            let (dir, br) =
                worktree::parse_add(&out.stdout_str()).ok_or("unexpected output from worktree add")?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "name": name,
                        "dir": dir,
                        "branch": br,
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("{dir}\t{br}");
            }
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Diff { name, json, host } => {
            if !worktree::valid_name(&name) {
                return Err(format!("invalid worktree name {name:?}"));
            }
            let target = Target::connect(&host)?;
            let out = target.exec_ok(&worktree::diff_script(&name), b"")?;
            let diff = out.stdout_str();
            if json {
                let parsed = acc_core::item::parse_unified(&diff, "");
                println!("{}", serde_json::to_string_pretty(&parsed).unwrap_or_default());
            } else {
                print!("{diff}");
            }
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Merge {
            name,
            message,
            squash,
            host,
        } => {
            if !worktree::valid_name(&name) {
                return Err(format!("invalid worktree name {name:?}"));
            }
            let target = Target::connect(&host)?;
            let out = target.exec_raw(&worktree::merge_script(&name, &message, squash), b"")?;
            if out.code == Some(worktree::EXIT_CONFLICT) {
                return Err("merge conflict (nothing was merged; worktree commit kept)".into());
            }
            out.ok().map_err(|e| e.to_string())?;
            println!("merged worktree {name}");
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Discard { name, host } => {
            if !worktree::valid_name(&name) {
                return Err(format!("invalid worktree name {name:?}"));
            }
            let target = Target::connect(&host)?;
            target.exec_ok(&worktree::discard_script(&name), b"")?;
            println!("discarded worktree {name}");
            Ok(ExitCode::SUCCESS)
        }
    }
}
