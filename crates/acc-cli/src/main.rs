//! `acc`: command-line front end to `acc-core`, `acc-accounts`, and `acc-ssh`.

mod accounts;
mod doctor;
mod host;
mod run;
mod session_rt;

use std::io::{Read as _, Write as _};
use std::process::ExitCode;

use acc_core::detached::{SessionDir, Status};
use acc_core::sandbox::{Preset, Sandbox};
use acc_core::session::SessionSpec;
use acc_ssh::Detached;
use clap::{Args, Parser, Subcommand};

use crate::host::{HostArgs, Target, parse_harness};

#[derive(Debug, Parser)]
#[command(
    name = "acc",
    version,
    about = "Agent Control Core CLI: drive, inspect, configure and test CLI agent harnesses locally or over SSH"
)]
struct Cli {
    #[command(subcommand)]
    command: TopCmd,
}

#[derive(Debug, Subcommand)]
enum TopCmd {
    /// Probe installed harnesses, sign-in status, version compatibility, and sandbox support (local or --ssh).
    Doctor(doctor::DoctorArgs),
    /// List supported harnesses, installed versions, and compatibility status.
    Harnesses(doctor::HarnessesArgs),
    /// Check sign-in status, sign in/out, and manage account profiles (`acc-accounts`).
    Accounts(accounts::AccountsArgs),
    /// Drive any harness through `acc_core::session::Session` (local detached or --ssh).
    Run(Box<run::RunArgs>),
    /// Alias for `acc run` restricted to native ACP harnesses (cursor, copilot, opencode, agy).
    Acp(Box<run::RunArgs>),
    /// List, stop, revive, or prune detached sessions on an SSH host.
    #[command(name = "ssh-sessions")]
    SshSessions(SshSessionsArgs),
    /// Print raw sans-IO host shell scripts (pipe to `sh` or `ssh host sh`).
    Script(ScriptArgs),
    /// Decode raw harness wire output from stdin into ACC Events (NDJSON).
    Decode {
        /// Harness name (`claude`, `codex`, `pi`, `cursor`, `copilot`, `opencode`, `agy`).
        harness: String,
    },
}

#[derive(Debug, Clone, Args)]
struct SshSessionsArgs {
    dest: String,
    #[arg(long, value_name = "KEY")]
    identity: Option<String>,
    #[arg(long)]
    insecure: bool,
    #[arg(long, value_name = "SHA256")]
    fingerprint: Vec<String>,
    #[arg(long, value_name = "HOST:PORT")]
    proxy: Option<String>,
    #[arg(long)]
    proxy_local_dns: bool,
    #[arg(long, value_name = "ID")]
    stop: Vec<String>,
    #[arg(long, value_name = "ID")]
    revive: Vec<String>,
    #[arg(long)]
    prune: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Args)]
struct ScriptArgs {
    #[command(subcommand)]
    command: ScriptCmd,
}

#[derive(Debug, Clone, Subcommand)]
enum ScriptCmd {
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
    Attach {
        id: String,
        #[arg(default_value_t = 0)]
        offset: u64,
    },
    Input {
        id: String,
    },
    Status {
        id: String,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.command {
        TopCmd::Doctor(a) => doctor::doctor(a),
        TopCmd::Harnesses(a) => doctor::harnesses(a),
        TopCmd::Accounts(a) => accounts::run(a),
        TopCmd::Run(a) => run::run(*a, false),
        TopCmd::Acp(a) => run::run(*a, true),
        TopCmd::SshSessions(a) => ssh_sessions(a),
        TopCmd::Script(a) => run_script(a),
        TopCmd::Decode { harness } => decode(&harness),
    };
    match res {
        Ok(code) => code,
        Err(e) => {
            eprintln!("acc: {e}");
            ExitCode::from(2)
        }
    }
}

fn ssh_sessions(args: SshSessionsArgs) -> Result<ExitCode, String> {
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
        target.block_on(session_rt::ManagedSession::revive(
            target.host().clone(),
            id,
            &tag,
            None,
        ))?;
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
    if args.json {
        println!("{}", serde_json::to_string_pretty(&listed).unwrap_or_default());
        return Ok(ExitCode::SUCCESS);
    }
    if listed.is_empty() {
        println!("no detached sessions on {}", args.dest);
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
            .map(|s| format!("{} in {}", s.launch.program, s.cwd))
            .unwrap_or_default();
        println!("{:<20} {status:<28} {:>9} B  {what}", l.id, l.status.size());
    }
    Ok(ExitCode::SUCCESS)
}

fn run_script(args: ScriptArgs) -> Result<ExitCode, String> {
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
            let sb_on = sandbox.is_some()
                || !sandbox_write.is_empty()
                || !sandbox_hide.is_empty()
                || sandbox_show_credentials
                || require_sandbox;
            if sb_on {
                let preset = match sandbox.as_deref().unwrap_or("workspace") {
                    "workspace" => Preset::Workspace,
                    "read-only" | "readonly" | "read_only" => Preset::ReadOnly,
                    other => return Err(format!("unknown sandbox preset {other:?}")),
                };
                let sb = Sandbox {
                    preset,
                    write: sandbox_write,
                    hide: sandbox_hide,
                    show_credentials: sandbox_show_credentials,
                };
                let mut rules = acc_core::sandbox::rules(h, &sb);
                rules.required = require_sandbox;
                spec.sandbox = Some(rules);
            }
            dir(&id)?.launch_script(&spec, &cwd)
        }
        ScriptCmd::Attach { id, offset } => dir(&id)?.attach_script(offset),
        ScriptCmd::Input { id } => dir(&id)?.input_script(),
        ScriptCmd::Status { id } => dir(&id)?.status_script(),
    };
    print!("{script}");
    Ok(ExitCode::SUCCESS)
}

fn decode(harness: &str) -> Result<ExitCode, String> {
    let h = parse_harness(harness)?;
    let spec = SessionSpec::new("decode", h, "/", h.launch(None), 0);
    let mut session = acc_core::session::Session::attach(spec, "decode").map_err(|e| e.to_string())?;
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let mut buf = [0u8; 65536];
    loop {
        let n = stdin.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(ExitCode::SUCCESS);
        }
        for u in session.feed(&buf[..n], 0) {
            let line = serde_json::to_string(&u.event).unwrap_or_default();
            writeln!(stdout, "{line}").map_err(|e| e.to_string())?;
        }
    }
}
