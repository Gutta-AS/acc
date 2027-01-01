//! `acc run`: drives any harness through `acc_core::session::Session` on
//! either the local host (`Host::local()`) or a remote SSH host (`--ssh`).
//!
//! Split into three single-responsibility modules:
//! - [`mod@self`]: CLI flags, `LaunchRequest` construction, and `tokio::select!` driver loop.
//! - [`printer`]: readable / NDJSON event & transcript formatting.
//! - [`repl`]: interactive `:command` line parser.

mod printer;
mod repl;

use std::collections::BTreeMap;
use std::io::BufRead as _;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use acc_core::command::Command;
use acc_core::harness::Launcher;
use acc_core::sandbox::Sandbox;
use acc_core::session::{LaunchRequest, SessionMcpServer};
use acc_core::state::RunState;
use acc_core::{Event, Harness};
use acc_ssh::{ManagedSession, PollResult, WireRecorder};
use clap::Args;
use tokio::sync::mpsc;

use crate::host::{
    HostArgs, Target, new_session_id, parse_harness, parse_kv, read_image_attachment, short_name,
};
use crate::launch_args::{load_policy, parse_sandbox, parse_spend_cap};

use printer::Printer;
use repl::{LocalAction, parse_interactive_line};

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
        parse_sandbox(
            self.sandbox.as_deref(),
            &self.sandbox_write,
            &self.sandbox_hide,
            self.sandbox_show_credentials,
            self.require_sandbox,
        )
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
                .ok_or("could not parse worktree add output")?;
            if !args.json && !args.updates_json {
                eprintln!("acc: worktree {wt_name} at {wt_dir} (branch {branch})");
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use acc_core::sandbox::Preset;
    use acc_core::session::{SpendCap, SpendUnit};

    use super::*;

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
}
