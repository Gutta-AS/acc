//! `acc script`: print raw sans-IO host shell scripts.

use std::process::ExitCode;

use acc_core::detached::{self, SessionDir};
use acc_core::watch::{self, Hook};
use acc_core::worktree;
use clap::{Args, Subcommand};

use crate::host::parse_harness;
use crate::launch_args::parse_sandbox;

#[derive(Debug, Clone, Args)]
pub struct ScriptArgs {
    #[command(subcommand)]
    pub command: ScriptCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ScriptCmd {
    /// Print detached session launch script.
    Launch {
        harness: String,
        id: String,
        cwd: String,
        resume: Option<String>,
        #[arg(long, value_name = "PRESET", num_args = 0..=1, default_missing_value = "workspace")]
        sandbox: Option<String>,
        #[arg(long = "sandbox-write")]
        sandbox_write: Vec<String>,
        #[arg(long = "sandbox-hide")]
        sandbox_hide: Vec<String>,
        #[arg(long)]
        sandbox_show_credentials: bool,
        #[arg(long)]
        require_sandbox: bool,
    },
    /// Print detached session attach script.
    Attach {
        id: String,
        #[arg(default_value_t = 0)]
        offset: u64,
    },
    /// Print detached session FIFO input script.
    Input { id: String },
    /// Print detached session status script.
    Status { id: String },
    /// Print host session listing script.
    List,
    /// Print session stop (SIGTERM) script.
    Stop { id: String },
    /// Print session kill (SIGTERM + SIGKILL) script.
    Kill {
        id: String,
        #[arg(long, default_value_t = 3000)]
        grace_ms: u64,
    },
    /// Print session remove script.
    Remove { id: String },
    /// Print harness availability probe script.
    Probe,
    /// Print sandbox capability probe script.
    ProbeSandbox,
    /// Print worktree add script.
    WorktreeAdd {
        cwd: String,
        name: String,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        fetch: bool,
    },
    /// Print watch follower script.
    Watch {
        harness: String,
        id: String,
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        webhook: Option<String>,
    },
    /// Print skills listing script.
    SkillsList {
        #[arg(long)]
        project: Option<String>,
    },
}

pub fn run_script(args: ScriptArgs) -> Result<ExitCode, String> {
    let dir = |id: &str| SessionDir::new(id).ok_or_else(|| format!("invalid session id {id:?}"));
    let script = match args.command {
        ScriptCmd::Launch {
            harness,
            id,
            cwd,
            resume,
            sandbox,
            sandbox_write,
            sandbox_hide,
            sandbox_show_credentials,
            require_sandbox,
        } => {
            let h = parse_harness(&harness)?;
            let mut spec = h.launch(resume.as_deref());
            if let Some(sb) = parse_sandbox(
                sandbox.as_deref(),
                &sandbox_write,
                &sandbox_hide,
                sandbox_show_credentials,
                require_sandbox,
            )? {
                let mut rules = acc_core::sandbox::rules(h, &sb);
                rules.required = require_sandbox;
                spec.sandbox = Some(rules);
            }
            dir(&id)?.launch_script(&spec, &cwd)
        }
        ScriptCmd::Attach { id, offset } => dir(&id)?.attach_script(offset),
        ScriptCmd::Input { id } => dir(&id)?.input_script(),
        ScriptCmd::Status { id } => dir(&id)?.status_script(),
        ScriptCmd::List => detached::list_script(),
        ScriptCmd::Stop { id } => dir(&id)?.stop_script(),
        ScriptCmd::Kill { id, grace_ms } => dir(&id)?.kill_script(grace_ms),
        ScriptCmd::Remove { id } => dir(&id)?.remove_script(),
        ScriptCmd::Probe => acc_core::harness::probe_script(),
        ScriptCmd::ProbeSandbox => acc_core::sandbox::probe_script().to_owned(),
        ScriptCmd::WorktreeAdd {
            cwd,
            name,
            base,
            branch,
            fetch,
        } => {
            if !worktree::valid_name(&name) {
                return Err(format!("invalid worktree name {name:?}"));
            }
            worktree::add_script_with(&cwd, &name, base.as_deref(), branch.as_deref(), fetch)
        }
        ScriptCmd::Watch {
            harness,
            id,
            command,
            webhook,
        } => {
            let h = parse_harness(&harness)?;
            let hook = match (command, webhook) {
                (Some(_), Some(_)) => return Err("pass either --command or --webhook".into()),
                (Some(cmd), None) => Some(Hook::Command { command: cmd }),
                (None, Some(url)) => Some(Hook::Webhook { url }),
                (None, None) => None,
            };
            watch::watch_script(&dir(&id)?, h, hook.as_ref())
        }
        ScriptCmd::SkillsList { project } => {
            let scope = match project {
                Some(dir) => acc_loadout::Scope::Project { dir },
                None => acc_loadout::Scope::User,
            };
            acc_loadout::skills::list_script(&scope)
        }
    };
    print!("{script}");
    Ok(ExitCode::SUCCESS)
}
