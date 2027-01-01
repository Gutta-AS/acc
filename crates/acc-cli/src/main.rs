//! `acc`: full-parity command-line front end to `acc-core`, `acc-accounts`,
//! and `acc-ssh`.

mod accounts;
mod doctor;
mod flow;
mod host;
mod launch_args;
mod loadout;
mod ops;
mod race;
mod run;
mod sessions;
mod test_runner;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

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
    /// Alias for `acc run` restricted to native ACP harnesses (cursor, copilot, opencode, agy, vibe).
    Acp(Box<run::RunArgs>),
    /// Run multiple (harness, model) entries concurrently on the same task in isolated git worktrees.
    Race(race::RaceArgs),
    /// Validate, run, and inspect composable multi-agent workflows (`acc-flow`).
    Flow(flow::FlowArgs),
    /// Manage detached sessions (list, status, stop, kill, remove, prune, revive, logs, send, snapshot, transcript, tui).
    Sessions(sessions::SessionsArgs),
    /// Legacy alias for managing detached sessions on an SSH host.
    #[command(name = "ssh-sessions")]
    SshSessions(sessions::SshSessionsArgs),
    /// Manage per-session git worktrees (add, diff, merge, discard).
    Worktree(ops::WorktreeArgs),
    /// Inspect and rewind per-turn working-tree checkpoints (list, diff, restore, prune).
    Checkpoint(ops::CheckpointArgs),
    /// Start host-side detached event watchers and read `events.ndjson`.
    Watch(ops::WatchArgs),
    /// Sync ACC permission rules into native harness settings files or dry-run rule matching.
    Policy(ops::PolicyArgs),
    /// Manage cross-harness skills (`acc-loadout::skills`).
    Skills(loadout::SkillsArgs),
    /// Manage cross-harness MCP server configs (`acc-loadout::mcp`).
    Mcp(loadout::McpArgs),
    /// Roll up token, cost, and quota usage across sessions (`acc_core::usage::roll_up`).
    Usage(ops::UsageArgs),
    /// Follow multiple session logs/exits/events or arbitrary files on one multiplexed stream.
    #[command(name = "fan-in")]
    FanIn(ops::FanInArgs),
    /// SSH utilities: generate ed25519 key pairs or execute POSIX scripts on a host.
    Ssh(ops::SshArgs),
    /// Decode raw harness wire output from stdin into ACC Events (or a folded Transcript).
    Decode(ops::DecodeArgs),
    /// Print raw sans-IO host shell scripts (pipe to `sh` or `ssh host sh`).
    Script(ops::ScriptArgs),
    /// Run automated host & cross-harness conformance tests with wire recording on failure.
    Test(test_runner::TestArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.command {
        TopCmd::Doctor(a) => doctor::doctor(a),
        TopCmd::Harnesses(a) => doctor::harnesses(a),
        TopCmd::Accounts(a) => accounts::run(a),
        TopCmd::Run(a) => run::run(*a, false),
        TopCmd::Acp(a) => run::run(*a, true),
        TopCmd::Race(a) => race::run(a),
        TopCmd::Flow(a) => flow::run(a),
        TopCmd::Sessions(a) => sessions::run(a),
        TopCmd::SshSessions(a) => sessions::run_legacy_ssh_sessions(a),
        TopCmd::Worktree(a) => ops::run_worktree(a),
        TopCmd::Checkpoint(a) => ops::run_checkpoint(a),
        TopCmd::Watch(a) => ops::run_watch(a),
        TopCmd::Policy(a) => ops::run_policy(a),
        TopCmd::Skills(a) => loadout::run_skills(a),
        TopCmd::Mcp(a) => loadout::run_mcp(a),
        TopCmd::Usage(a) => ops::run_usage(a),
        TopCmd::FanIn(a) => ops::run_fan_in(a),
        TopCmd::Ssh(a) => ops::run_ssh(a),
        TopCmd::Decode(a) => ops::run_decode(a),
        TopCmd::Script(a) => ops::run_script(a),
        TopCmd::Test(a) => test_runner::run(a),
    };
    match res {
        Ok(code) => code,
        Err(e) => {
            eprintln!("acc: {e}");
            ExitCode::from(2)
        }
    }
}
