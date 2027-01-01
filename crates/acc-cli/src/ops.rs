//! Host & core operations: `worktree`, `checkpoint`, `watch`, `policy`,
//! `usage`, `fan-in`, `ssh`, `decode`, and `script`.

use std::io::{Read as _, Write as _};
use std::process::ExitCode;

use acc_core::Harness;
use acc_core::acp::{AcpConfig, AcpDriver, Start};
use acc_core::checkpoint;
use acc_core::claude::{ClaudeConfig, ClaudeDriver};
use acc_core::codex::{CodexConfig, CodexDriver};
use acc_core::detached::{self, FanInParser, FeedEntry, FeedPath, SessionDir};
use acc_core::driver::Driver;
use acc_core::pi::PiDriver;
use acc_core::policy::{self, Policy, Request, Rule};
use acc_core::sandbox::{Preset, Sandbox};
use acc_core::session::SessionSpec;
use acc_core::transcript::Transcript;
use acc_core::usage::{self, UsageRecord};
use acc_core::watch::{self, Hook};
use acc_core::worktree;
use acc_ssh::StreamMsg;
use clap::{Args, Subcommand};

use crate::host::{HostArgs, Target, parse_harness};
use crate::sessions::replay_session;

// ---- worktree --------------------------------------------------------------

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

// ---- checkpoint ------------------------------------------------------------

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

// ---- watch -----------------------------------------------------------------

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

// ---- policy ----------------------------------------------------------------

#[derive(Debug, Clone, Args)]
pub struct PolicyArgs {
    #[command(subcommand)]
    pub command: PolicyCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum PolicyCmd {
    /// Merge ACC policy rules into a harness's native settings file on the host.
    Sync {
        harness: String,
        cwd: String,
        /// `Rule` JSON object (repeatable).
        #[arg(long = "rule", value_name = "JSON")]
        rules: Vec<String>,
        /// JSON file containing a `Policy` (`{"rules":[...]}`) or an array of `Rule`s.
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        /// Print the merged file without writing it.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Evaluate a policy against a JSON `Request` locally.
    Test {
        #[arg(long = "rule", value_name = "JSON")]
        rules: Vec<String>,
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        /// `policy::Request` JSON object.
        #[arg(long, value_name = "JSON")]
        request: String,
        #[arg(long, default_value = ".")]
        cwd: String,
    },
}

fn load_rules(rule_args: &[String], file: Option<&str>) -> Result<Vec<Rule>, String> {
    let mut rules = Vec::new();
    if let Some(path) = file {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        if let Ok(pol) = serde_json::from_str::<Policy>(&text) {
            rules.extend(pol.rules);
        } else {
            let list: Vec<Rule> =
                serde_json::from_str(&text).map_err(|e| format!("invalid policy/rules JSON {path}: {e}"))?;
            rules.extend(list);
        }
    }
    for raw in rule_args {
        let r: Rule = serde_json::from_str(raw).map_err(|e| format!("invalid --rule JSON: {e}"))?;
        rules.push(r);
    }
    Ok(rules)
}

pub fn run_policy(args: PolicyArgs) -> Result<ExitCode, String> {
    match args.command {
        PolicyCmd::Sync {
            harness,
            cwd,
            rules,
            file,
            dry_run,
            host,
        } => {
            let h = parse_harness(&harness)?;
            let rules = load_rules(&rules, file.as_deref())?;
            let target = Target::connect(&host)?;
            let cwd = target.resolve_cwd(&cwd)?;
            let read_script = policy::settings_read_script(h, &cwd)
                .ok_or_else(|| format!("{} has no native permission rules file", h.display_name()))?;
            let write_script = policy::settings_write_script(h, &cwd)
                .ok_or_else(|| format!("{} has no native permission rules file", h.display_name()))?;
            let existing = target.exec_ok(&read_script, b"")?.stdout_str();
            let (merged, skipped) =
                policy::merge_settings(h, &existing, &rules, &cwd).map_err(|e| e.to_string())?;
            if !skipped.is_empty() {
                eprintln!(
                    "acc: {} rule(s) not representable by {} (indexes: {:?})",
                    skipped.len(),
                    h.display_name(),
                    skipped
                );
            }
            if dry_run {
                print!("{merged}");
            } else {
                target.exec_ok(&write_script, merged.as_bytes())?;
                println!(
                    "synced {} rule(s) into {}",
                    rules.len() - skipped.len(),
                    h.display_name()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        PolicyCmd::Test {
            rules,
            file,
            request,
            cwd,
        } => {
            let policy = Policy {
                rules: load_rules(&rules, file.as_deref())?,
            };
            let req: Request =
                serde_json::from_str(&request).map_err(|e| format!("invalid --request JSON: {e}"))?;
            match policy.decide(&req, &cwd) {
                Some((decision, idx)) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "decision": decision,
                            "rule_index": idx,
                        }))
                        .unwrap_or_default()
                    );
                }
                None => println!("null"),
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

// ---- usage -----------------------------------------------------------------

#[derive(Debug, Clone, Args)]
pub struct UsageArgs {
    /// Specific session ids to roll up (defaults to all sessions on the host).
    #[arg(long = "session", value_name = "ID")]
    pub sessions: Vec<String>,
    /// Roll up from a JSON file of `UsageRecord`s instead of replaying host sessions.
    #[arg(long, value_name = "PATH")]
    pub records_file: Option<String>,
    /// Local timezone UTC offset in minutes for daily buckets (e.g. 60 for UTC+1).
    #[arg(long, default_value_t = 0)]
    pub utc_offset: i32,
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub host: HostArgs,
}

pub fn run_usage(args: UsageArgs) -> Result<ExitCode, String> {
    let records: Vec<UsageRecord> = if let Some(path) = &args.records_file {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("invalid usage records JSON {path}: {e}"))?
    } else {
        let target = Target::connect(&args.host)?;
        let ids: Vec<String> = if !args.sessions.is_empty() {
            args.sessions.clone()
        } else {
            target
                .block_on(acc_ssh::list(target.host()))
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|l| l.spec_json.is_some())
                .map(|l| l.id)
                .collect()
        };
        let mut out = Vec::new();
        for id in ids {
            if let Ok(session) = replay_session(&target, &id) {
                out.push(session.usage_record());
            }
        }
        out
    };

    let rollup = usage::roll_up(&records, args.utc_offset);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&rollup).unwrap_or_default());
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "total: in={} out={} cost=${:.4}",
        rollup.total.input_tokens, rollup.total.output_tokens, rollup.total.cost_usd
    );
    for (unit, amt) in &rollup.total.other_costs {
        println!("  other cost: {amt} {unit}");
    }
    for acc in &rollup.accounts {
        println!(
            "  account {:?} ({:?}/{:?}): {} session(s), in={} out={} ${:.4}",
            acc.harness,
            acc.account.as_deref().unwrap_or("-"),
            acc.plan.as_deref().unwrap_or("-"),
            acc.sessions,
            acc.spend.input_tokens,
            acc.spend.output_tokens,
            acc.spend.cost_usd
        );
    }
    for day in &rollup.days {
        println!(
            "  {}: in={} out={} ${:.4}",
            day.date, day.spend.input_tokens, day.spend.output_tokens, day.spend.cost_usd
        );
    }
    Ok(ExitCode::SUCCESS)
}

// ---- fan-in ----------------------------------------------------------------

#[derive(Debug, Clone, Args)]
pub struct FanInArgs {
    /// Follow a session's log (`ID` or `ID:OFFSET`; repeatable).
    #[arg(long = "log", value_name = "ID[:OFFSET]")]
    pub logs: Vec<String>,
    /// Follow a session's exit file (`ID` or `ID:OFFSET`; repeatable).
    #[arg(long = "exit", value_name = "ID[:OFFSET]")]
    pub exits: Vec<String>,
    /// Follow a session's host events (`ID` or `ID:OFFSET`; repeatable).
    #[arg(long = "events", value_name = "ID[:OFFSET]")]
    pub events: Vec<String>,
    /// Follow an arbitrary file (`KEY=PATH` or `KEY=PATH:OFFSET`; repeatable).
    #[arg(long = "file", value_name = "KEY=PATH[:OFFSET]")]
    pub files: Vec<String>,
    /// Emit each line as JSON `{key, offset, line}`.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub host: HostArgs,
}

fn split_id_offset(s: &str) -> Result<(&str, u64), String> {
    match s.rsplit_once(':') {
        Some((id, off)) => Ok((id, off.parse().map_err(|_| format!("invalid offset {off:?}"))?)),
        None => Ok((s, 0)),
    }
}

pub fn run_fan_in(args: FanInArgs) -> Result<ExitCode, String> {
    let mut entries = Vec::new();
    for s in &args.logs {
        let (id, offset) = split_id_offset(s)?;
        entries.push(FeedEntry {
            key: format!("log:{id}"),
            path: FeedPath::SessionLog(id.to_owned()),
            offset,
        });
    }
    for s in &args.exits {
        let (id, offset) = split_id_offset(s)?;
        entries.push(FeedEntry {
            key: format!("exit:{id}"),
            path: FeedPath::SessionExit(id.to_owned()),
            offset,
        });
    }
    for s in &args.events {
        let (id, offset) = split_id_offset(s)?;
        entries.push(FeedEntry {
            key: format!("events:{id}"),
            path: FeedPath::SessionEvents(id.to_owned()),
            offset,
        });
    }
    for s in &args.files {
        let (key, rest) = s
            .split_once('=')
            .ok_or_else(|| format!("expected KEY=PATH[:OFFSET], got {s:?}"))?;
        let (path, offset) = split_id_offset(rest)?;
        entries.push(FeedEntry {
            key: key.to_owned(),
            path: FeedPath::File(path.to_owned()),
            offset,
        });
    }
    if entries.is_empty() {
        return Err("pass at least one --log, --exit, --events, or --file entry".into());
    }
    let target = Target::connect(&args.host)?;
    let script = detached::fan_in_script(&entries);
    let mut parser = FanInParser::new(&entries);
    target.block_on(async {
        let mut stream = target.host().open(&script).await.map_err(|e| e.to_string())?;
        loop {
            match stream.recv().await {
                StreamMsg::Stdout(bytes) => {
                    for line in parser.feed(&bytes) {
                        let text = String::from_utf8_lossy(&line.bytes);
                        if args.json {
                            let v = serde_json::json!({
                                "key": line.key,
                                "offset": line.offset,
                                "line": text.trim_end_matches('\n'),
                            });
                            println!("{}", serde_json::to_string(&v).unwrap_or_default());
                        } else {
                            print!("{}\t{text}", line.key);
                        }
                    }
                }
                StreamMsg::Stderr(_) => {}
                StreamMsg::Exited(_) | StreamMsg::Lost => break,
            }
        }
        Ok::<(), String>(())
    })?;
    Ok(ExitCode::SUCCESS)
}

// ---- ssh -------------------------------------------------------------------

#[derive(Debug, Clone, Args)]
pub struct SshArgs {
    #[command(subcommand)]
    pub command: SshCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SshCmd {
    /// Generate an ed25519 SSH key pair (`acc_ssh::generate_key`).
    Keygen {
        #[arg(long, default_value = "acc")]
        comment: String,
        /// Write OpenSSH private key to this file (else prints JSON).
        #[arg(long)]
        out_private: Option<String>,
        /// Write `authorized_keys` public key line to this file.
        #[arg(long)]
        out_public: Option<String>,
    },
    /// Execute a POSIX shell script on the local or remote host.
    Exec {
        script: String,
        #[command(flatten)]
        host: HostArgs,
    },
}

/// Writes `bytes` to a file only its owner can read, from before the first
/// byte is in it.
fn write_private(path: &str, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // `mode` applies only to a file it creates.
    #[cfg(unix)]
    if file.metadata()?.is_file() {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)
}

pub fn run_ssh(args: SshArgs) -> Result<ExitCode, String> {
    match args.command {
        SshCmd::Keygen {
            comment,
            out_private,
            out_public,
        } => {
            let pair = acc_ssh::generate_key(&comment).map_err(|e| e.to_string())?;
            if out_private.is_none() && out_public.is_none() {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "public_key": pair.public_key,
                        "private_key": pair.private_key,
                    }))
                    .unwrap_or_default()
                );
                return Ok(ExitCode::SUCCESS);
            }
            if let Some(p) = out_private {
                write_private(&p, pair.private_key.as_bytes()).map_err(|e| format!("write {p}: {e}"))?;
                eprintln!("wrote private key to {p}");
            }
            if let Some(p) = out_public {
                std::fs::write(&p, format!("{}\n", pair.public_key))
                    .map_err(|e| format!("write {p}: {e}"))?;
                eprintln!("wrote public key to {p}");
            } else {
                println!("{}", pair.public_key);
            }
            Ok(ExitCode::SUCCESS)
        }
        SshCmd::Exec { script, host } => {
            let target = Target::connect(&host)?;
            let out = target.exec_raw(&script, b"")?;
            let _ = std::io::stdout().write_all(&out.stdout);
            let _ = std::io::stderr().write_all(&out.stderr);
            Ok(ExitCode::from(
                out.code.and_then(|c| u8::try_from(c).ok()).unwrap_or(1),
            ))
        }
    }
}

// ---- decode ----------------------------------------------------------------

#[derive(Debug, Clone, Args)]
pub struct DecodeArgs {
    /// Harness or protocol to decode (`claude`, `codex`, `pi`, `cursor`, `copilot`, `opencode`, `agy`, `vibe`, `acp`).
    pub harness: String,
    /// Working directory context for ACP decoding.
    #[arg(long, default_value = "/")]
    pub cwd: String,
    /// Emit folded `Transcript` JSON at EOF instead of streaming `Event` NDJSON.
    #[arg(long)]
    pub transcript: bool,
    /// Exit non-zero if any `Event::Unrecognized` is decoded.
    #[arg(long)]
    pub fail_on_unrecognized: bool,
}

pub fn run_decode(args: DecodeArgs) -> Result<ExitCode, String> {
    let mut driver: Box<dyn Driver> = match args.harness.to_ascii_lowercase().as_str() {
        "acp" => Box::new(AcpDriver::new(
            Harness::Opencode,
            AcpConfig::new(&args.cwd, Start::Attach),
        )),
        other => match parse_harness(other)? {
            Harness::Claude => Box::new(ClaudeDriver::new(ClaudeConfig::default())),
            Harness::Codex => Box::new(CodexDriver::new(CodexConfig::default())),
            Harness::Pi => Box::new(PiDriver::new()),
            h @ (Harness::Cursor
            | Harness::Copilot
            | Harness::Opencode
            | Harness::Antigravity
            | Harness::Vibe) => Box::new(AcpDriver::new(h, AcpConfig::new(&args.cwd, Start::Attach))),
        },
    };
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let mut buf = [0u8; 65536];
    let mut transcript = Transcript::new();
    let mut unrecognized = 0usize;
    loop {
        let n = stdin.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        for ev in driver.on_output(&buf[..n]) {
            if matches!(ev, acc_core::Event::Unrecognized { .. }) {
                unrecognized += 1;
            }
            if args.transcript {
                let _ = transcript.apply(&ev);
            } else {
                let line = serde_json::to_string(&ev).unwrap_or_default();
                writeln!(stdout, "{line}").map_err(|e| e.to_string())?;
            }
        }
    }
    if args.transcript {
        writeln!(
            stdout,
            "{}",
            serde_json::to_string_pretty(&transcript).unwrap_or_default()
        )
        .map_err(|e| e.to_string())?;
    }
    if args.fail_on_unrecognized && unrecognized > 0 {
        eprintln!("acc: decoded {unrecognized} unrecognized event(s)");
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

// ---- script ----------------------------------------------------------------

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

#[cfg(test)]
mod tests {
    use super::*;
    use acc_core::policy::Decision;

    #[test]
    fn splits_an_optional_offset_off_an_id() {
        assert_eq!(split_id_offset("s1"), Ok(("s1", 0)));
        assert_eq!(split_id_offset("s1:42"), Ok(("s1", 42)));
        // Only the last colon separates the offset, so paths may hold others.
        assert_eq!(split_id_offset("/tmp/a:b:7"), Ok(("/tmp/a:b", 7)));
        assert!(split_id_offset("s1:").is_err());
        assert!(split_id_offset("s1:-1").is_err());
    }

    #[test]
    fn loads_rules_from_a_policy_or_an_array_before_the_arguments() {
        let path = std::env::temp_dir().join(crate::host::new_session_id("acc-cli-rules"));
        let file = path.to_str().unwrap();
        let arg = [r#"{"decision":"allow","tool":"read"}"#.to_owned()];
        for text in [
            r#"{"rules":[{"decision":"deny","tool":"shell"}]}"#,
            r#"[{"decision":"deny","tool":"shell"}]"#,
        ] {
            std::fs::write(&path, text).unwrap();
            let rules = load_rules(&arg, Some(file)).unwrap();
            let got: Vec<_> = rules.iter().map(|r| (r.decision, r.tool.as_deref())).collect();
            assert_eq!(
                got,
                [(Decision::Deny, Some("shell")), (Decision::Allow, Some("read"))]
            );
        }
        std::fs::write(&path, "{}").unwrap();
        assert!(load_rules(&[], Some(file)).unwrap_err().contains(file));
        std::fs::remove_file(&path).unwrap();

        assert!(load_rules(&[], Some(file)).is_err());
        assert!(load_rules(&["nope".into()], None).is_err());
        assert_eq!(load_rules(&[], None), Ok(Vec::new()));
    }
}
