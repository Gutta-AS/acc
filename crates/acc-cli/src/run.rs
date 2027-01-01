//! `acc run`: drives any harness through `acc_core::session::Session` on
//! either the local host (`Host::local()`) or a remote SSH host (`--ssh`).
//!
//! Exercises the exact same detached-session state machine that Swift, Kotlin,
//! WASM and Node bindings use: full `LaunchRequest`, replay-safe attach,
//! snapshot/restore, revive, relaunches (fork / restart-only options / handoff
//! / switch-account), live permission policy, checkpoints, worktrees,
//! sandboxing, session progress, and wire recording.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead as _, Write as _};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use acc_core::command::{Command, OptionId};
use acc_core::event::{ItemKind, PlanStatus};
use acc_core::harness::Launcher;
use acc_core::item::ItemDetail;
use acc_core::policy::Policy;
use acc_core::sandbox::{Preset, Sandbox};
use acc_core::session::{LaunchRequest, Session, SessionMcpServer, SpendCap, SpendUnit, Update};
use acc_core::state::RunState;
use acc_core::{Event, Harness};
use clap::Args;
use tokio::sync::mpsc;

use crate::host::{
    HostArgs, Target, new_session_id, parse_harness, parse_kv, read_image_attachment, short_name, tui_command,
};
use crate::session_rt::{ManagedSession, PollResult, WireRecorder};

pub const HELP: &str = "\
type a prompt, or one of:
  :interrupt                         cancel the running turn
  :compact [hint]                    compact conversation context
  :new                               start a new conversation in the same process
  :fork                              fork the session (relaunches if needed, e.g. Claude)
  :rename <name>                     rename the session
  :review                            ask the harness to run a review
  :shell <cmd>                       run a harness shell command
  :refresh                           refresh options, commands, usage and quota
  :authenticate <method-id>          run ACP authentication method from AuthRequired
  :switch-account [name]             relaunch under another account profile (omit for default)
  :handoff <harness> [prompt]        hand off conversation to another harness
  :relayed <text>                    send a synthetic/relayed prompt
  :image <path> [prompt]             send a prompt with an inline image attachment
  :answer [request-id] <option-id>   answer a permission request (default: latest)
  :answers [request-id] <json>       answer multi-part questions, e.g. [[\"A\"],[\"B\",\"C\"]]
  :set <model|effort|mode|permission> <value>
  :invoke <name> [args]              run a slash command from :commands
  :policy <json|clear>               set or clear a live permission policy
  :snapshot [path]                   print or save Session::snapshot() JSON
  :commands  :options  :state  :spec :permissions  :progress
  :transcript  :subagents  :children <id>  :usage  :tui
  {\"type\": ...}                      any acc_core Command as JSON
end input (Ctrl-D) to finish after the current turn (or detach with --detach / --ssh)";

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    /// Harness to drive (claude, codex, cursor, copilot, pi, opencode, agy, vibe).
    /// Optional when --attach or --revive is specified.
    pub harness: Option<String>,
    /// Working directory on the target host.
    #[arg(default_value = ".")]
    pub cwd: String,

    /// Explicit detached session id (defaults to a generated id).
    #[arg(long, value_name = "ID")]
    pub id: Option<String>,
    /// Leave the session running on the host when stdin closes (always true with --ssh).
    #[arg(long)]
    pub detach: bool,
    /// Keep the local session directory under ~/.acc/s/<id> after stopping.
    #[arg(long)]
    pub keep: bool,
    /// Rejoin an existing detached session by id (local or --ssh).
    #[arg(long, value_name = "ID")]
    pub attach: Option<String>,
    /// Revive an interrupted or exited session under the same id.
    #[arg(long, value_name = "ID")]
    pub revive: Option<String>,
    /// Restore session state from a saved snapshot JSON file (with --attach).
    #[arg(long, value_name = "PATH")]
    pub snapshot: Option<String>,
    /// Write `Session::snapshot()` JSON to this path when exiting.
    #[arg(long, value_name = "PATH")]
    pub snapshot_out: Option<String>,

    /// Resume a harness-native session id.
    #[arg(long, value_name = "NATIVE_ID")]
    pub resume: Option<String>,
    /// With --resume, fork into a new session.
    #[arg(long)]
    pub fork: bool,
    /// Model name/id.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    /// Permission / yolo mode (e.g. plan, auto, yolo, never, :workspace, allow_all).
    #[arg(long, value_name = "MODE")]
    pub permission: Option<String>,
    /// Agent persona (Copilot --agent).
    #[arg(long, value_name = "AGENT")]
    pub agent: Option<String>,
    /// Run under an account profile (`acc accounts profile add`).
    #[arg(long, value_name = "NAME")]
    pub account: Option<String>,
    /// Session title.
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,
    /// Initial prompt sent as soon as the harness is ready.
    #[arg(long, value_name = "TEXT")]
    pub prompt: Option<String>,
    /// Image file(s) attached to --prompt.
    #[arg(long = "attach-image", value_name = "PATH")]
    pub attach_image: Vec<String>,
    /// Append instructions to the harness's system prompt.
    #[arg(long, value_name = "TEXT")]
    pub system_prompt: Option<String>,
    /// Read appended system prompt instructions from a file.
    #[arg(long, value_name = "PATH")]
    pub system_prompt_file: Option<String>,
    /// Ask the agent to maintain a to-do list so session progress shows steps.
    #[arg(long)]
    pub ask_for_plan: bool,
    /// Per-session MCP server JSON (`SessionMcpServer` object; repeatable).
    #[arg(long = "mcp", value_name = "JSON")]
    pub mcp: Vec<String>,
    /// JSON file containing an array of `SessionMcpServer` objects.
    #[arg(long = "mcp-file", value_name = "PATH")]
    pub mcp_file: Option<String>,
    /// Spend cap as `AMOUNT:usd` or `AMOUNT:credits` (Claude / Copilot).
    #[arg(long, value_name = "AMOUNT:UNIT")]
    pub spend_cap: Option<String>,
    /// Claude only: deny unapproved tool calls instead of waiting for approval.
    #[arg(long)]
    pub deny_instead_of_prompting: bool,

    /// Run in git worktree NAME (`~/.acc/w/NAME`, branch `acc/NAME`), created or reused.
    #[arg(long, value_name = "NAME")]
    pub worktree: Option<String>,
    /// Create a fresh git worktree before launch (optional name, defaults to session id).
    #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
    pub worktree_new: Option<String>,
    /// Base commit/ref for --worktree-new / --worktree.
    #[arg(long, value_name = "REF")]
    pub worktree_base: Option<String>,
    /// Branch name for --worktree-new (defaults to acc/<name>).
    #[arg(long, value_name = "BRANCH")]
    pub worktree_branch: Option<String>,
    /// Fetch remote before creating --worktree-new.
    #[arg(long)]
    pub worktree_fetch: bool,

    /// Enable per-turn git working-tree checkpoints.
    #[arg(long)]
    pub checkpoints: bool,

    /// Confine the harness with Seatbelt (macOS) or bubblewrap (Linux).
    #[arg(long, value_name = "PRESET", num_args = 0..=1, default_missing_value = "workspace")]
    pub sandbox: Option<String>,
    /// Extra writable path(s) in the sandbox.
    #[arg(long = "sandbox-write", value_name = "PATH")]
    pub sandbox_write: Vec<String>,
    /// Extra hidden path(s) in the sandbox.
    #[arg(long = "sandbox-hide", value_name = "PATH")]
    pub sandbox_hide: Vec<String>,
    /// Leave credentials readable inside the sandbox.
    #[arg(long)]
    pub sandbox_show_credentials: bool,
    /// Fail launch if the host cannot apply the sandbox instead of running unconfined.
    #[arg(long)]
    pub require_sandbox: bool,

    /// Override harness executable path (sets `Launcher::program`).
    #[arg(long, value_name = "PATH")]
    pub program: Option<String>,
    /// Wrapper command argv prefix (sets `Launcher::prefix`; repeatable).
    #[arg(long = "launcher-prefix", value_name = "ARG")]
    pub launcher_prefix: Vec<String>,
    /// Extra flags appended after the harness's own args (sets `Launcher::args`).
    #[arg(long = "launcher-arg", value_name = "ARG")]
    pub launcher_arg: Vec<String>,
    /// Session metadata label `KEY=VALUE` (stored in spec.json; repeatable).
    #[arg(long = "label", value_name = "KEY=VAL")]
    pub label: Vec<String>,

    /// Live permission `Policy` JSON.
    #[arg(long, value_name = "JSON")]
    pub policy: Option<String>,
    /// Read live permission `Policy` JSON from a file.
    #[arg(long, value_name = "PATH")]
    pub policy_file: Option<String>,

    /// Record raw wire logs (`in.ndjson`, `out.ndjson`, `err.txt`, `events.ndjson`, `spec.json`, `transcript.json`) to DIR.
    #[arg(long, value_name = "DIR")]
    pub record: Option<String>,
    /// Print normalized `Event`s as NDJSON.
    #[arg(long)]
    pub json: bool,
    /// Print full `Update` records (with `replay` and `item` change) as NDJSON.
    #[arg(long)]
    pub updates_json: bool,
    /// Show detailed events (`ItemUpdated`, `ItemCompleted`, `TurnDiff`, `Unrecognized`, `Native`).
    #[arg(short, long)]
    pub verbose: bool,
    /// Exit non-zero if any `Event::Unrecognized` is emitted during the session.
    #[arg(long)]
    pub fail_on_unrecognized: bool,
    /// Maximum runtime in seconds before ending the CLI loop.
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<u64>,

    #[command(flatten)]
    pub host: HostArgs,
}

impl RunArgs {
    pub fn build_sandbox(&self) -> Result<Option<Sandbox>, String> {
        let on = self.sandbox.is_some()
            || !self.sandbox_write.is_empty()
            || !self.sandbox_hide.is_empty()
            || self.sandbox_show_credentials
            || self.require_sandbox;
        if !on {
            return Ok(None);
        }
        let preset = match self.sandbox.as_deref().unwrap_or("workspace") {
            "workspace" => Preset::Workspace,
            "read-only" | "readonly" | "read_only" => Preset::ReadOnly,
            other => {
                return Err(format!(
                    "unknown sandbox preset {other:?} (expected 'workspace' or 'read-only')"
                ));
            }
        };
        Ok(Some(Sandbox {
            preset,
            write: self.sandbox_write.clone(),
            hide: self.sandbox_hide.clone(),
            show_credentials: self.sandbox_show_credentials,
        }))
    }
}

pub fn run(args: RunArgs, acp_only: bool) -> Result<ExitCode, String> {
    if args.attach.is_some() && args.revive.is_some() {
        return Err("cannot pass both --attach and --revive".into());
    }
    if args.snapshot.is_some() && args.attach.is_none() {
        return Err("--snapshot requires --attach".into());
    }
    let parsed_harness = match &args.harness {
        Some(h) => {
            let h = parse_harness(h)?;
            if acp_only && !h.native_acp() {
                return Err(format!("{} has no native ACP server", h.display_name()));
            }
            Some(h)
        }
        None if args.attach.is_some() || args.revive.is_some() => None,
        None => {
            return Err(
                "missing <harness> (claude, codex, cursor, copilot, pi, opencode, agy, vibe); \
                 or pass --attach <id> / --revive <id>"
                    .into(),
            );
        }
    };

    let target = Target::connect(&args.host)?;
    let client_tag = format!("cli{}", std::process::id());
    let recorder = match &args.record {
        Some(dir) => Some(WireRecorder::create(dir)?),
        None => None,
    };
    let policy = load_policy(args.policy.as_deref(), args.policy_file.as_deref())?;

    let is_rejoin = args.attach.is_some() || args.revive.is_some();
    let explicit_persist = args.detach
        || args.keep
        || args.id.is_some()
        || args.host.is_remote()
        || is_rejoin
        || args.checkpoints
        || args.worktree.is_some()
        || args.worktree_new.is_some();

    let mut managed = if let Some(attach_id) = &args.attach {
        let snap = match &args.snapshot {
            Some(path) => {
                Some(std::fs::read_to_string(path).map_err(|e| format!("read snapshot {path}: {e}"))?)
            }
            None => None,
        };
        target.block_on(ManagedSession::attach(
            target.host().clone(),
            attach_id,
            snap.as_deref(),
            &client_tag,
            recorder,
        ))?
    } else if let Some(revive_id) = &args.revive {
        target.block_on(ManagedSession::revive(
            target.host().clone(),
            revive_id,
            &client_tag,
            recorder,
        ))?
    } else {
        let harness = parsed_harness.ok_or("missing harness")?;
        let session_id = args.id.clone().unwrap_or_else(|| new_session_id("s"));
        let mut cwd = target.resolve_cwd(&args.cwd)?;
        let wt_requested = args
            .worktree_new
            .as_deref()
            .map(|n| if n.is_empty() { session_id.as_str() } else { n })
            .or(args.worktree.as_deref());
        let mut worktree = None;
        if let Some(wt_name) = wt_requested {
            if !acc_core::worktree::valid_name(wt_name) {
                return Err(format!("invalid worktree name {wt_name:?}"));
            }
            let script = acc_core::worktree::add_script_with(
                &cwd,
                wt_name,
                args.worktree_base.as_deref(),
                args.worktree_branch.as_deref(),
                args.worktree_fetch,
            );
            let out = target.exec_ok(&script, b"")?;
            let (wt_dir, branch) = acc_core::worktree::parse_add(&out.stdout_str())
                .ok_or("unexpected output from worktree add")?;
            if !args.json && !args.updates_json {
                eprintln!("acc: worktree {wt_name} ({branch}) at {wt_dir}");
            }
            cwd = wt_dir;
            worktree = Some(wt_name.to_owned());
        }

        let req = build_launch_request(&args, harness, cwd, worktree)?;
        target.block_on(ManagedSession::launch(
            target.host().clone(),
            &session_id,
            req,
            &client_tag,
            recorder,
        ))?
    };

    if let Some(pol) = policy {
        let updates = managed.session_mut().set_policy(Some(pol));
        target.block_on(managed.flush_transmit())?;
        if let Some(rec) = managed.recorder_mut() {
            rec.record_updates(&updates);
        }
    }

    let json_mode = args.json || args.updates_json;
    let mut printer = Printer::new(
        managed.session().harness(),
        args.json,
        args.updates_json,
        args.verbose,
    );
    if !json_mode {
        let verb = if args.attach.is_some() {
            "attached to"
        } else if args.revive.is_some() {
            "revived"
        } else {
            "started"
        };
        let where_str = args.host.display_dest();
        eprintln!(
            "acc: {verb} {} (session {}) on {where_str} in {}; :help for commands",
            managed.session().harness().display_name(),
            managed.id(),
            managed.session().spec().cwd,
        );
    }

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Option<String>>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if stdin_tx.send(Some(line)).is_err() {
                return;
            }
        }
        let _ = stdin_tx.send(None);
    });

    let deadline = args.timeout.map(|s| Instant::now() + Duration::from_secs(s));
    let mut busy = args.prompt.is_some() || !args.attach_image.is_empty();
    // A rejoined session may be mid-turn; known once its log is replayed.
    // Apart from `busy`, which a prompt sent from here sets.
    let mut rejoining = args.attach.is_some();
    let mut eof = false;
    let mut queued: Vec<Command> = Vec::new();
    let mut timed_out = false;

    let loop_res: Result<(), String> = target.block_on(async {
        loop {
            if let Some(dl) = deadline
                && Instant::now() >= dl
            {
                timed_out = true;
                break;
            }
            let remaining = deadline.map(|dl| dl.saturating_duration_since(Instant::now()));

            if rejoining
                && !managed.session().is_replaying()
                && (eof
                    || matches!(
                        managed.session().state().map(|s| &s.state),
                        Some(RunState::Idle | RunState::Done | RunState::Error)
                    ))
            {
                rejoining = false;
            }
            if eof && !busy && !rejoining && queued.is_empty() {
                break;
            }

            tokio::select! {
                // Only `wait` may be cancelled by a line from stdin: `handle`
                // would lose the updates and replies it has in hand.
                ready = managed.wait(remaining) => {
                    let Some(polled) = managed.handle(ready?).await? else { continue };
                    match polled {
                        PollResult::Updates(updates) => {
                            let mut became_ready = false;
                            for u in &updates {
                                became_ready |= matches!(u.event, Event::SessionStarted { .. });
                                if !u.replay && matches!(u.event, Event::TurnCompleted) {
                                    busy = false;
                                    rejoining = false;
                                }
                                printer.update(u, managed.session());
                            }
                            if became_ready {
                                for cmd in std::mem::take(&mut queued) {
                                    dispatch_command(&mut managed, cmd, &mut printer, &mut busy, &mut queued).await?;
                                }
                            }
                        }
                        PollResult::Exited(_code, updates) => {
                            for u in &updates {
                                printer.update(u, managed.session());
                            }
                            break;
                        }
                        PollResult::TimedOut => {
                            timed_out = true;
                            break;
                        }
                    }
                }
                maybe_line = stdin_rx.recv(), if !eof => {
                    match maybe_line {
                        Some(Some(line)) => {
                            match parse_interactive_line(&line, managed.session(), &printer) {
                                LocalAction::None => {}
                                LocalAction::Command(cmd) => {
                                    if queued.is_empty() {
                                        dispatch_command(&mut managed, cmd, &mut printer, &mut busy, &mut queued).await?;
                                    } else {
                                        queued.push(cmd);
                                    }
                                }
                                LocalAction::SetPolicy(pol) => {
                                    let updates = managed.session_mut().set_policy(pol);
                                    managed.flush_transmit().await?;
                                    for u in &updates {
                                        printer.update(u, managed.session());
                                    }
                                    if !json_mode {
                                        eprintln!("acc: policy updated");
                                    }
                                }
                                LocalAction::Snapshot(path) => {
                                    match managed.session().snapshot() {
                                        Some(snap) => {
                                            if let Some(p) = path {
                                                std::fs::write(&p, &snap)
                                                    .map_err(|e| format!("write snapshot {p}: {e}"))?;
                                                eprintln!("acc: snapshot written to {p}");
                                            } else {
                                                println!("{snap}");
                                            }
                                        }
                                        None => eprintln!("acc: snapshot unavailable for this session"),
                                    }
                                }
                            }
                        }
                        Some(None) | None => eof = true,
                    }
                }
            }
        }
        Ok(())
    });

    // Reported after the cleanup below, which must run either way.
    let snapshot_res = match (&args.snapshot_out, managed.session().snapshot()) {
        (Some(path), Some(snap)) => {
            std::fs::write(path, snap).map_err(|e| format!("write snapshot {path}: {e}"))
        }
        _ => Ok(()),
    };

    target.block_on(managed.capture_stderr_to_recorder());

    let detach = args.detach || args.host.is_remote();
    if detach {
        if !managed.is_exited() && !json_mode {
            let ssh_flag = args
                .host
                .ssh
                .as_deref()
                .map(|d| format!(" --ssh {d}"))
                .unwrap_or_default();
            eprintln!(
                "acc: detached; {} keeps running. Rejoin with: acc run {}{} --attach {}",
                managed.session().harness().display_name(),
                short_name(managed.session().harness()),
                ssh_flag,
                managed.id()
            );
        }
    } else if explicit_persist {
        let _ = target.block_on(managed.stop_all());
    } else {
        let _ = target.block_on(managed.remove_all());
    }

    loop_res?;
    snapshot_res?;

    if timed_out {
        eprintln!("acc: timed out after {}s", args.timeout.unwrap_or(0));
        return Ok(ExitCode::from(124));
    }
    if args.fail_on_unrecognized && !managed.unrecognized().is_empty() {
        eprintln!(
            "acc: {} unrecognized event(s) received (--fail-on-unrecognized)",
            managed.unrecognized().len()
        );
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

async fn dispatch_command(
    managed: &mut ManagedSession,
    cmd: Command,
    printer: &mut Printer,
    busy: &mut bool,
    queued: &mut Vec<Command>,
) -> Result<(), String> {
    let starts_turn = matches!(
        cmd,
        Command::Prompt { .. } | Command::Invoke { .. } | Command::Review | Command::Handoff { .. }
    );
    match managed.send(cmd.clone()).await {
        Ok((updates, relaunched)) => {
            *busy |= starts_turn;
            if let Some(new_id) = relaunched {
                printer.harness = managed.session().harness();
                if !printer.json && !printer.updates_json {
                    eprintln!(
                        "acc: relaunched as {} (session {new_id})",
                        managed.session().harness().display_name()
                    );
                }
            }
            for u in &updates {
                printer.update(u, managed.session());
            }
            Ok(())
        }
        Err(e) if e.contains("not started") || e.contains("has not started") => {
            queued.push(cmd);
            Ok(())
        }
        Err(e) => {
            eprintln!("acc: {e}");
            Ok(())
        }
    }
}

fn build_launch_request(
    args: &RunArgs,
    harness: Harness,
    cwd: String,
    worktree: Option<String>,
) -> Result<LaunchRequest, String> {
    let mut attachments = Vec::new();
    for path in &args.attach_image {
        attachments.push(read_image_attachment(path)?);
    }
    let system_prompt = match (&args.system_prompt, &args.system_prompt_file) {
        (Some(_), Some(_)) => {
            return Err("pass either --system-prompt or --system-prompt-file, not both".into());
        }
        (Some(s), None) => Some(s.clone()),
        (None, Some(path)) => {
            Some(std::fs::read_to_string(path).map_err(|e| format!("read system prompt {path}: {e}"))?)
        }
        (None, None) => None,
    };
    let mut mcp_servers: Vec<SessionMcpServer> = Vec::new();
    for raw in &args.mcp {
        let srv: SessionMcpServer =
            serde_json::from_str(raw).map_err(|e| format!("invalid --mcp JSON: {e}"))?;
        mcp_servers.push(srv);
    }
    if let Some(path) = &args.mcp_file {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read mcp file {path}: {e}"))?;
        let more: Vec<SessionMcpServer> =
            serde_json::from_str(&text).map_err(|e| format!("invalid MCP file JSON {path}: {e}"))?;
        mcp_servers.extend(more);
    }
    let spend_cap = match &args.spend_cap {
        Some(raw) => Some(parse_spend_cap(raw)?),
        None => None,
    };
    let launcher =
        if args.program.is_some() || !args.launcher_prefix.is_empty() || !args.launcher_arg.is_empty() {
            Some(Launcher {
                prefix: args.launcher_prefix.clone(),
                program: args.program.clone(),
                args: args.launcher_arg.clone(),
            })
        } else {
            None
        };
    let mut labels = BTreeMap::new();
    for kv in &args.label {
        let (k, v) = parse_kv(kv)?;
        labels.insert(k, v);
    }
    let sandbox = args.build_sandbox()?;

    Ok(LaunchRequest {
        harness: Some(harness),
        cwd,
        model: args.model.clone(),
        permission: args.permission.clone(),
        agent: args.agent.clone(),
        resume: args.resume.clone(),
        fork: args.fork,
        title: args.title.clone(),
        prompt: args.prompt.clone(),
        attachments,
        parent: None,
        replaces_parent: false,
        labels,
        launcher,
        worktree,
        sandbox,
        require_sandbox: args.require_sandbox,
        deny_instead_of_prompting: args.deny_instead_of_prompting,
        system_prompt,
        ask_for_plan: args.ask_for_plan,
        mcp_servers,
        spend_cap,
        checkpoints: args.checkpoints,
        account: args.account.clone(),
        allow_account_switch: false,
    })
}

pub fn parse_spend_cap(raw: &str) -> Result<SpendCap, String> {
    let (amt, unit) = raw
        .split_once(':')
        .ok_or_else(|| format!("invalid --spend-cap {raw:?} (expected AMOUNT:usd or AMOUNT:credits)"))?;
    let amount: f64 = amt
        .parse()
        .map_err(|_| format!("invalid spend cap amount {amt:?}"))?;
    let unit = match unit.to_ascii_lowercase().as_str() {
        "usd" => SpendUnit::Usd,
        "credits" | "credit" => SpendUnit::Credits,
        other => return Err(format!("unknown spend unit {other:?} (expected usd or credits)")),
    };
    Ok(SpendCap { amount, unit })
}

pub fn load_policy(raw: Option<&str>, file: Option<&str>) -> Result<Option<Policy>, String> {
    match (raw, file) {
        (Some(_), Some(_)) => Err("pass either --policy or --policy-file, not both".into()),
        (Some(s), None) => serde_json::from_str::<Policy>(s)
            .map(Some)
            .map_err(|e| format!("invalid --policy JSON: {e}")),
        (None, Some(path)) => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("read policy {path}: {e}"))?;
            serde_json::from_str::<Policy>(&text)
                .map(Some)
                .map_err(|e| format!("invalid policy JSON in {path}: {e}"))
        }
        (None, None) => Ok(None),
    }
}

enum LocalAction {
    None,
    Command(Command),
    SetPolicy(Option<Policy>),
    Snapshot(Option<String>),
}

fn parse_interactive_line(line: &str, session: &Session, printer: &Printer) -> LocalAction {
    let line = line.trim();
    if line.is_empty() {
        return LocalAction::None;
    }
    if line.starts_with('{') {
        return match serde_json::from_str::<Command>(line) {
            Ok(cmd) => LocalAction::Command(cmd),
            Err(e) => {
                eprintln!("acc: invalid command JSON: {e}");
                LocalAction::None
            }
        };
    }
    let Some(rest) = line.strip_prefix(':') else {
        return LocalAction::Command(Command::prompt(line));
    };
    let (verb, tail) = match rest.split_once(char::is_whitespace) {
        Some((v, t)) => (v, t.trim()),
        None => (rest, ""),
    };
    match verb {
        "interrupt" => LocalAction::Command(Command::Interrupt),
        "refresh" => LocalAction::Command(Command::Refresh),
        "compact" => LocalAction::Command(Command::Compact {
            hint: (!tail.is_empty()).then(|| tail.to_owned()),
        }),
        "new" => LocalAction::Command(Command::New),
        "fork" => LocalAction::Command(Command::Fork),
        "review" => LocalAction::Command(Command::Review),
        "rename" => {
            if tail.is_empty() {
                eprintln!("acc: usage: :rename <name>");
                LocalAction::None
            } else {
                LocalAction::Command(Command::Rename {
                    name: tail.to_owned(),
                })
            }
        }
        "shell" => {
            if tail.is_empty() {
                eprintln!("acc: usage: :shell <command>");
                LocalAction::None
            } else {
                LocalAction::Command(Command::Shell {
                    command: tail.to_owned(),
                })
            }
        }
        "authenticate" => {
            if tail.is_empty() {
                eprintln!("acc: usage: :authenticate <method-id>");
                LocalAction::None
            } else {
                LocalAction::Command(Command::Authenticate {
                    method_id: tail.to_owned(),
                })
            }
        }
        "switch-account" => LocalAction::Command(Command::SwitchAccount {
            account: (!tail.is_empty()).then(|| tail.to_owned()),
        }),
        "relayed" => {
            if tail.is_empty() {
                eprintln!("acc: usage: :relayed <text>");
                LocalAction::None
            } else {
                LocalAction::Command(Command::relayed(tail))
            }
        }
        "handoff" => {
            let mut parts = tail.splitn(2, char::is_whitespace);
            let Some(h) = parts.next().filter(|s| !s.is_empty()) else {
                eprintln!("acc: usage: :handoff <harness> [prompt]");
                return LocalAction::None;
            };
            match parse_harness(h) {
                Ok(harness) => LocalAction::Command(Command::Handoff {
                    harness,
                    prompt: parts
                        .next()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                }),
                Err(e) => {
                    eprintln!("acc: {e}");
                    LocalAction::None
                }
            }
        }
        "image" => {
            let mut parts = tail.splitn(2, char::is_whitespace);
            let Some(path) = parts.next().filter(|s| !s.is_empty()) else {
                eprintln!("acc: usage: :image <path> [prompt]");
                return LocalAction::None;
            };
            match read_image_attachment(path) {
                Ok(att) => LocalAction::Command(Command::Prompt {
                    text: parts.next().unwrap_or("").trim().to_owned(),
                    attachments: vec![att],
                    synthetic: false,
                }),
                Err(e) => {
                    eprintln!("acc: {e}");
                    LocalAction::None
                }
            }
        }
        "answer" => {
            let mut words = tail.splitn(2, char::is_whitespace);
            match (
                words.next().filter(|s| !s.is_empty()),
                words.next().map(str::trim).filter(|s| !s.is_empty()),
            ) {
                (Some(r), Some(o)) => LocalAction::Command(Command::AnswerPermission {
                    request_id: r.to_owned(),
                    option_id: o.to_owned(),
                }),
                (Some(o), None) => match latest_request(session, printer) {
                    Some(r) => LocalAction::Command(Command::AnswerPermission {
                        request_id: r,
                        option_id: o.to_owned(),
                    }),
                    None => {
                        eprintln!("acc: no permission request is pending");
                        LocalAction::None
                    }
                },
                _ => {
                    eprintln!("acc: usage: :answer [request-id] <option-id>");
                    LocalAction::None
                }
            }
        }
        "answers" => {
            let (req_id, json_part) = if tail.starts_with('[') {
                (latest_request(session, printer), tail)
            } else {
                let mut words = tail.splitn(2, char::is_whitespace);
                (
                    words.next().filter(|s| !s.is_empty()).map(str::to_owned),
                    words.next().unwrap_or("").trim(),
                )
            };
            let Some(request_id) = req_id else {
                eprintln!("acc: no permission/question request is pending");
                return LocalAction::None;
            };
            match serde_json::from_str::<Vec<Vec<String>>>(json_part) {
                Ok(answers) => LocalAction::Command(Command::AnswerPermission {
                    request_id,
                    option_id: acc_core::question::encode(&answers),
                }),
                Err(e) => {
                    eprintln!("acc: expected JSON array of string arrays, e.g. [[\"A\"]]: {e}");
                    LocalAction::None
                }
            }
        }
        "invoke" => {
            let mut words = tail.splitn(2, char::is_whitespace);
            let Some(name) = words.next().filter(|s| !s.is_empty()) else {
                eprintln!("acc: usage: :invoke <name> [args]");
                return LocalAction::None;
            };
            LocalAction::Command(Command::Invoke {
                name: name.to_owned(),
                args: words.next().unwrap_or("").trim().to_owned(),
            })
        }
        "set" => {
            let mut words = tail.splitn(2, char::is_whitespace);
            let Some(id) = words.next().filter(|s| !s.is_empty()) else {
                eprintln!("acc: usage: :set <model|effort|mode|permission> <value>");
                return LocalAction::None;
            };
            let Some(value) = words.next().map(str::trim).filter(|s| !s.is_empty()) else {
                eprintln!("acc: usage: :set {id} <value>");
                return LocalAction::None;
            };
            let id = match id {
                "model" => OptionId::Model,
                "effort" => OptionId::Effort,
                "mode" => OptionId::Mode,
                "permission" => OptionId::Permission,
                other => {
                    eprintln!("acc: unknown option {other:?}");
                    return LocalAction::None;
                }
            };
            LocalAction::Command(Command::SetOption {
                id,
                value: value.to_owned(),
            })
        }
        "policy" => {
            if tail.is_empty() {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&session.policy()).unwrap_or_default()
                );
                LocalAction::None
            } else if tail.eq_ignore_ascii_case("clear") || tail.eq_ignore_ascii_case("none") {
                LocalAction::SetPolicy(None)
            } else {
                match serde_json::from_str::<Policy>(tail) {
                    Ok(p) => LocalAction::SetPolicy(Some(p)),
                    Err(e) => {
                        eprintln!("acc: invalid policy JSON: {e}");
                        LocalAction::None
                    }
                }
            }
        }
        "snapshot" => LocalAction::Snapshot((!tail.is_empty()).then(|| tail.to_owned())),
        "commands" => {
            println!(
                "{}",
                serde_json::to_string_pretty(session.commands()).unwrap_or_default()
            );
            LocalAction::None
        }
        "options" => {
            println!(
                "{}",
                serde_json::to_string_pretty(session.options()).unwrap_or_default()
            );
            LocalAction::None
        }
        "state" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&session.state()).unwrap_or_default()
            );
            LocalAction::None
        }
        "progress" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&session.progress().view()).unwrap_or_default()
            );
            LocalAction::None
        }
        "spec" => {
            println!(
                "{}",
                serde_json::to_string_pretty(session.spec()).unwrap_or_default()
            );
            LocalAction::None
        }
        "permissions" => {
            println!(
                "{}",
                serde_json::to_string_pretty(session.permissions()).unwrap_or_default()
            );
            LocalAction::None
        }
        "transcript" => {
            println!(
                "{}",
                serde_json::to_string_pretty(session.transcript().items()).unwrap_or_default()
            );
            LocalAction::None
        }
        "subagents" => {
            let list: Vec<_> = session.transcript().subagents().collect();
            println!("{}", serde_json::to_string_pretty(&list).unwrap_or_default());
            LocalAction::None
        }
        "children" => {
            if tail.is_empty() {
                eprintln!("acc: usage: :children <parent-item-id>");
            } else {
                let list: Vec<_> = session.transcript().children(tail).collect();
                println!("{}", serde_json::to_string_pretty(&list).unwrap_or_default());
            }
            LocalAction::None
        }
        "usage" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&session.usage_record()).unwrap_or_default()
            );
            LocalAction::None
        }
        "tui" => {
            println!("{}", tui_command(session.harness(), &session.spec().cwd));
            LocalAction::None
        }
        _ => {
            eprintln!("{HELP}");
            LocalAction::None
        }
    }
}

fn latest_request(session: &Session, printer: &Printer) -> Option<String> {
    session
        .permissions()
        .last()
        .map(|p| p.request_id.clone())
        .or_else(|| printer.last_request.clone())
}

/// Prints events as readable lines, Event NDJSON (`--json`), or Update NDJSON (`--updates-json`).
pub struct Printer {
    pub harness: Harness,
    pub json: bool,
    pub updates_json: bool,
    pub verbose: bool,
    kinds: HashMap<String, ItemKind>,
    mid_line: bool,
    last_request: Option<String>,
}

impl Printer {
    pub fn new(harness: Harness, json: bool, updates_json: bool, verbose: bool) -> Self {
        Self {
            harness,
            json,
            updates_json,
            verbose,
            kinds: HashMap::new(),
            mid_line: false,
            last_request: None,
        }
    }

    fn line(&mut self, text: &str) {
        if self.mid_line {
            println!();
            self.mid_line = false;
        }
        println!("{text}");
    }

    pub fn update(&mut self, update: &Update, session: &Session) {
        if let Event::PermissionRequested { request_id, .. } = &update.event {
            self.last_request = Some(request_id.clone());
        }
        if self.updates_json {
            println!("{}", serde_json::to_string(update).unwrap_or_default());
            return;
        }
        if self.json {
            println!("{}", serde_json::to_string(&update.event).unwrap_or_default());
            return;
        }
        self.event(&update.event, session);
    }

    fn event(&mut self, event: &Event, session: &Session) {
        match event {
            Event::SessionStarted { native_id, model, .. } => {
                let label = |m: &str| {
                    let def = session.options().iter().find(|o| o.id == OptionId::Model);
                    def.map_or(m, |d| d.label(m)).to_owned()
                };
                let model = model
                    .as_deref()
                    .map(|m| format!(" ({})", label(m)))
                    .unwrap_or_default();
                self.line(&format!("● session {native_id}{model}"));
                self.line(&format!(
                    "  resume later with: acc run {} --resume {native_id}",
                    short_name(self.harness)
                ));
            }
            Event::StateChanged(s) => {
                let state = match s.state {
                    RunState::Idle => "idle".to_owned(),
                    RunState::Working { progress: Some(p) } => format!("working {p}%"),
                    RunState::Working { progress: None } => "working".to_owned(),
                    RunState::Blocked { kind } => format!("blocked ({kind:?})").to_lowercase(),
                    RunState::Done => "done".to_owned(),
                    RunState::Waiting => "waiting for a background agent".to_owned(),
                    RunState::Error => "error".to_owned(),
                    RunState::Exited => "exited".to_owned(),
                };
                let msg = s.message.as_deref().map(|m| format!(": {m}")).unwrap_or_default();
                let view = session.progress().view();
                let prog = view
                    .counts
                    .map(|c| {
                        let step = view
                            .current_step
                            .map(|e| format!(" · {}", truncate(&e.content)))
                            .unwrap_or_default();
                        format!(" ({}/{}{step})", c.completed, c.total)
                    })
                    .unwrap_or_default();
                self.line(&format!("[state {state}{prog}{msg}]"));
            }
            Event::ItemStarted {
                id,
                kind,
                detail,
                parent,
                ..
            } => {
                self.kinds.insert(id.clone(), *kind);
                if self.mid_line {
                    println!();
                    self.mid_line = false;
                }
                if !matches!(
                    kind,
                    ItemKind::AgentMessage | ItemKind::UserMessage | ItemKind::Reasoning
                ) {
                    let prefix = if parent.is_some() { "  ↳" } else { "→" };
                    self.line(&format!("{prefix} {kind:?} {}", summary(detail)));
                }
            }
            Event::ItemDelta { id, text } => {
                let kind = self.kinds.get(id).copied();
                if matches!(kind, None | Some(ItemKind::AgentMessage)) {
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                    self.mid_line = !text.ends_with('\n');
                }
            }
            Event::ItemUpdated { id, detail, .. } if self.verbose => {
                self.line(&format!("↻ item {id} {}", summary(detail)));
            }
            Event::ItemCompleted { id, status, .. } if self.verbose => {
                self.line(&format!("✓ item {id} ({status:?})"));
            }
            Event::ItemApproval { id, approval } if self.verbose => {
                self.line(&format!("✓ approval {id}: {approval:?}"));
            }
            Event::AuthRequired { message, methods } => {
                self.line(&format!("! auth required: {message}"));
                for m in methods {
                    let desc = m.description.as_deref().unwrap_or("");
                    self.line(&format!("    {:<16} {} {desc}", m.id, m.name));
                }
                self.line("  authenticate with :authenticate <method-id>");
            }
            Event::PermissionRequested {
                request_id,
                kind,
                title,
                options,
                native,
                ..
            } => {
                self.line(&format!("? {kind:?}: {title}"));
                let qs = acc_core::question::parse(native);
                if !qs.is_empty() {
                    for (idx, q) in qs.iter().enumerate() {
                        self.line(&format!("  Q{}: {}", idx + 1, q.question));
                        for opt in &q.options {
                            self.line(&format!("      - {}", opt.label));
                        }
                    }
                    self.line(&format!(
                        "  answer with :answers [[\"...\"]]   (request {request_id})"
                    ));
                } else {
                    for o in options {
                        self.line(&format!("    {:<16} {}", o.id, o.label));
                    }
                    self.line(&format!(
                        "  answer with :answer <option-id>   (request {request_id})"
                    ));
                }
            }
            Event::PermissionResolved { request_id } => {
                if self.last_request.as_deref() == Some(request_id) {
                    self.last_request = None;
                }
            }
            Event::Usage(u) => {
                let mut parts = Vec::new();
                if let (Some(i), Some(o)) = (u.input_tokens, u.output_tokens) {
                    parts.push(format!("tokens in {i} out {o}"));
                }
                if let Some(c) = u.cost_usd {
                    parts.push(format!("${c:.4}"));
                }
                if let Some(other) = &u.other_cost {
                    parts.push(format!("{} {}", other.amount, other.currency));
                }
                match (u.context_used, u.context_window) {
                    (Some(used), Some(w)) => parts.push(format!("context {used}/{w}")),
                    (Some(used), None) => parts.push(format!("context {used}")),
                    _ => {}
                }
                if !parts.is_empty() {
                    self.line(&format!("[usage {}]", parts.join(", ")));
                }
            }
            Event::Quota(q) => {
                for w in &q.windows {
                    let pct = w
                        .used_percent
                        .map(|p| format!(" {p:.0}% used"))
                        .unwrap_or_default();
                    let status = w.status.as_deref().map(|s| format!(" {s}")).unwrap_or_default();
                    self.line(&format!("[quota {}{pct}{status}]", w.id));
                }
            }
            Event::Notice { message } => self.line(&format!("! {message}")),
            Event::TurnCompleted => self.line("✓ turn completed"),
            Event::TitleChanged { title } => self.line(&format!("[title {title}]")),
            Event::Panel(panel) => {
                self.line(&format!("▤ {}", panel.title));
                for section in &panel.sections {
                    if let Some(title) = &section.title {
                        self.line(&format!("  {title}"));
                    }
                    for row in &section.rows {
                        let value = row.value.as_deref().map(|v| format!(": {v}")).unwrap_or_default();
                        self.line(&format!("    {}{value}", row.label));
                    }
                }
            }
            Event::Plan(plan) => {
                self.line("☰ plan");
                for e in &plan.entries {
                    let mark = match e.status {
                        PlanStatus::Pending => ' ',
                        PlanStatus::InProgress => '~',
                        PlanStatus::Completed => 'x',
                    };
                    self.line(&format!("  [{mark}] {}", e.content));
                }
            }
            Event::PlanRemoved { id } if self.verbose => {
                self.line(&format!("[plan removed {id}]"));
            }
            Event::Goal { goal: Some(g) } => {
                self.line(&format!("[goal {}]", truncate(&g.objective)));
            }
            Event::TurnDiff { diff, .. } if self.verbose => {
                self.line(&format!("[turn-diff {} bytes]", diff.len()));
            }
            Event::Unrecognized { raw } if self.verbose => {
                self.line(&format!("[unrecognized {}]", truncate(&raw.to_string())));
            }
            Event::Native { kind, .. } if self.verbose => {
                self.line(&format!("[native {kind}]"));
            }
            Event::Exited { code } => self.line(&format!(
                "● exited ({})",
                code.map_or("signal".into(), |c| c.to_string())
            )),
            Event::CommandsChanged => {}
            Event::OptionsChanged => {
                let current: Vec<String> = session
                    .options()
                    .iter()
                    .filter_map(|o| {
                        let id = format!("{:?}", o.id).to_lowercase();
                        Some(format!("{id}={}", o.current_label()?))
                    })
                    .collect();
                if !current.is_empty() {
                    self.line(&format!("[options {}]", current.join(" ")));
                }
            }
            Event::ItemUpdated { .. }
            | Event::ItemCompleted { .. }
            | Event::ItemApproval { .. }
            | Event::PlanRemoved { .. }
            | Event::Goal { goal: None }
            | Event::TurnDiff { .. }
            | Event::Unrecognized { .. }
            | Event::Native { .. } => {}
        }
    }
}

fn summary(detail: &ItemDetail) -> String {
    let s = match detail {
        ItemDetail::Tool {
            tool,
            progress: Some(progress),
            ..
        } => format!("{tool}: {progress}"),
        ItemDetail::Tool { tool, title, .. } if title.is_empty() => tool.clone(),
        ItemDetail::Tool { tool, title, .. } => format!("{tool}: {title}"),
        ItemDetail::Command { command, .. } => command.clone(),
        ItemDetail::FileChange { files, .. } => files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        ItemDetail::Subagent { description, .. } => description.clone(),
        ItemDetail::Text => String::new(),
    };
    truncate(&s)
}

fn truncate(s: &str) -> String {
    let s = s.replace('\n', " ");
    match s.char_indices().nth(100) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn test_session() -> Session {
        let req = LaunchRequest {
            harness: Some(Harness::Claude),
            cwd: "/tmp".into(),
            ..LaunchRequest::default()
        };
        Session::launch(req, "t1", "cli", 0).unwrap().0
    }

    fn parse(line: &str, last_request: Option<&str>) -> Option<Command> {
        let s = test_session();
        let mut p = Printer::new(Harness::Claude, false, false, false);
        p.last_request = last_request.map(str::to_owned);
        match parse_interactive_line(line, &s, &p) {
            LocalAction::Command(c) => Some(c),
            _ => None,
        }
    }

    #[test]
    fn parses_all_interactive_commands() {
        assert_eq!(parse("  hi there ", None), Some(Command::prompt("hi there")));
        assert_eq!(parse(":interrupt", None), Some(Command::Interrupt));
        assert_eq!(
            parse(":compact focus on tests", None),
            Some(Command::Compact {
                hint: Some("focus on tests".into())
            })
        );
        assert_eq!(
            parse(":rename my-chat", None),
            Some(Command::Rename {
                name: "my-chat".into()
            })
        );
        assert_eq!(parse(":review", None), Some(Command::Review));
        assert_eq!(
            parse(":shell ls -la", None),
            Some(Command::Shell {
                command: "ls -la".into()
            })
        );
        assert_eq!(
            parse(":authenticate cursor_login", None),
            Some(Command::Authenticate {
                method_id: "cursor_login".into()
            })
        );
        assert_eq!(
            parse(":switch-account work", None),
            Some(Command::SwitchAccount {
                account: Some("work".into())
            })
        );
        assert_eq!(
            parse(":switch-account", None),
            Some(Command::SwitchAccount { account: None })
        );
        assert_eq!(
            parse(":relayed from other", None),
            Some(Command::relayed("from other"))
        );
        assert_eq!(
            parse(":handoff codex continue please", None),
            Some(Command::Handoff {
                harness: Harness::Codex,
                prompt: Some("continue please".into()),
            })
        );
        assert_eq!(
            parse(":set model opus", None),
            Some(Command::SetOption {
                id: OptionId::Model,
                value: "opus".into()
            })
        );
        assert_eq!(
            parse(":invoke review src/lib.rs", None),
            Some(Command::Invoke {
                name: "review".into(),
                args: "src/lib.rs".into()
            })
        );
        assert_eq!(
            parse(":answer allow", Some("r1")),
            Some(Command::AnswerPermission {
                request_id: "r1".into(),
                option_id: "allow".into()
            })
        );
        assert_eq!(
            parse(":answers r2 [[\"Postgres\"],[\"A\",\"B\"]]", None),
            Some(Command::AnswerPermission {
                request_id: "r2".into(),
                option_id: r#"[["Postgres"],["A","B"]]"#.into()
            })
        );
        assert_eq!(parse("", None), None);
        assert_eq!(parse(":set colour red", None), None);
    }

    #[test]
    fn parses_spend_caps() {
        assert_eq!(
            parse_spend_cap("2.5:usd").unwrap(),
            SpendCap {
                amount: 2.5,
                unit: SpendUnit::Usd
            }
        );
        assert_eq!(
            parse_spend_cap("10:credits").unwrap(),
            SpendCap {
                amount: 10.0,
                unit: SpendUnit::Credits
            }
        );
        assert!(parse_spend_cap("bad").is_err());
    }

    #[test]
    fn spend_cap_units_ignore_case_and_reject_unknown_ones() {
        assert_eq!(parse_spend_cap("1:USD").unwrap().unit, SpendUnit::Usd);
        assert_eq!(parse_spend_cap("1:credit").unwrap().unit, SpendUnit::Credits);
        assert!(parse_spend_cap("1:eur").unwrap_err().contains("eur"));
        assert!(parse_spend_cap("much:usd").unwrap_err().contains("much"));
    }

    /// `acc run`'s flags, parsed as the command line would be.
    fn run_args(flags: &[&str]) -> RunArgs {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: RunArgs,
        }
        let argv = ["acc", "claude"].iter().chain(flags);
        <Cli as clap::Parser>::try_parse_from(argv).unwrap().args
    }

    fn request(flags: &[&str]) -> Result<LaunchRequest, String> {
        build_launch_request(&run_args(flags), Harness::Claude, "/w".into(), None)
    }

    #[test]
    fn launch_request_carries_the_flags() {
        let req = request(&[
            "--label",
            "a=1",
            "--label",
            "b=x=y",
            "--mcp",
            r#"{"name":"one","command":"srv"}"#,
            "--spend-cap",
            "2:usd",
            "--launcher-prefix",
            "nice",
            "--program",
            "/opt/claude",
            "--system-prompt",
            "Be brief",
        ])
        .unwrap();
        assert_eq!((req.harness, req.cwd.as_str()), (Some(Harness::Claude), "/w"));
        assert_eq!(req.labels["a"], "1");
        assert_eq!(req.labels["b"], "x=y");
        assert_eq!(req.mcp_servers.len(), 1);
        assert_eq!(req.mcp_servers[0].name, "one");
        assert_eq!(req.spend_cap.unwrap().unit, SpendUnit::Usd);
        assert_eq!(req.system_prompt.as_deref(), Some("Be brief"));
        let launcher = req.launcher.unwrap();
        assert_eq!(launcher.prefix, ["nice"]);
        assert_eq!(launcher.program.as_deref(), Some("/opt/claude"));

        // Nothing asked for: no launcher override and no sandbox.
        let plain = request(&[]).unwrap();
        assert!(plain.launcher.is_none() && plain.sandbox.is_none());
    }

    #[test]
    fn launch_request_rejects_bad_flags() {
        for flags in [
            &["--system-prompt", "a", "--system-prompt-file", "b"][..],
            &["--system-prompt-file", "/nonexistent/acc"],
            &["--mcp", "{}"],
            &["--label", "novalue"],
            &["--spend-cap", "5"],
            &["--sandbox", "loose"],
            &["--attach-image", "/nonexistent/acc.png"],
        ] {
            assert!(request(flags).is_err(), "{flags:?}");
        }
    }

    #[test]
    fn any_sandbox_flag_turns_the_sandbox_on() {
        let sandbox = |flags: &[&str]| run_args(flags).build_sandbox().unwrap();
        assert_eq!(sandbox(&[]), None);
        assert_eq!(sandbox(&["--sandbox"]).unwrap().preset, Preset::Workspace);
        assert_eq!(
            sandbox(&["--sandbox", "read-only"]).unwrap().preset,
            Preset::ReadOnly
        );
        let hide = sandbox(&["--sandbox-hide", "/secret"]).unwrap();
        assert_eq!(hide.preset, Preset::Workspace);
        assert_eq!(hide.hide, ["/secret"]);
        assert!(!hide.show_credentials);
        assert!(sandbox(&["--require-sandbox"]).is_some());
    }

    #[test]
    fn loads_a_policy_from_one_source_only() {
        let json = r#"{"rules":[{"decision":"deny","tool":"shell"}]}"#;
        assert_eq!(load_policy(None, None), Ok(None));
        assert_eq!(load_policy(Some(json), None).unwrap().unwrap().rules.len(), 1);
        assert!(load_policy(Some(json), Some("p.json")).is_err());
        assert!(load_policy(Some("{"), None).is_err());
        assert!(load_policy(None, Some("/nonexistent/acc.json")).is_err());
    }

    #[test]
    fn interactive_lines_reject_missing_or_bad_arguments() {
        for line in [
            ":rename",
            ":shell",
            ":authenticate",
            ":relayed",
            ":handoff",
            ":handoff emacs go",
            ":image",
            ":invoke",
            ":set model",
            ":answer",
            // An option alone needs a pending request to answer.
            ":answer allow",
            ":answers [[\"A\"]]",
            ":answers r1 nope",
            ":unknown",
            "{\"type\":\"nope\"}",
        ] {
            assert_eq!(parse(line, None), None, "{line}");
        }
    }

    #[test]
    fn interactive_lines_accept_json_and_explicit_requests() {
        let json = serde_json::to_string(&Command::Compact { hint: None }).unwrap();
        assert_eq!(parse(&json, None), Some(Command::Compact { hint: None }));
        assert_eq!(parse(":compact", None), Some(Command::Compact { hint: None }));
        // A named request wins over the latest one.
        assert_eq!(
            parse(":answer r2 deny", Some("r1")),
            Some(Command::AnswerPermission {
                request_id: "r2".into(),
                option_id: "deny".into()
            })
        );
        assert_eq!(
            parse(":answers [[\"A\"]]", Some("r1")),
            Some(Command::AnswerPermission {
                request_id: "r1".into(),
                option_id: r#"[["A"]]"#.into()
            })
        );
    }

    #[test]
    fn interactive_policy_sets_and_clears() {
        let session = test_session();
        let printer = Printer::new(Harness::Claude, false, false, false);
        let action = |line: &str| parse_interactive_line(line, &session, &printer);
        assert!(matches!(
            action(r#":policy {"rules":[]}"#),
            LocalAction::SetPolicy(Some(_))
        ));
        assert!(matches!(action(":policy CLEAR"), LocalAction::SetPolicy(None)));
        // A typo must not clear the policy in force.
        assert!(matches!(action(":policy clera"), LocalAction::None));
    }

    #[test]
    fn truncates_on_character_boundaries() {
        assert_eq!(truncate("a\nb"), "a b");
        let exact = "é".repeat(100);
        assert_eq!(truncate(&exact), exact);
        assert_eq!(truncate(&"é".repeat(101)), format!("{exact}…"));
    }
}
