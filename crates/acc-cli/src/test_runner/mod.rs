//! `acc test`: automated cross-harness conformance & regression test runner.
//!
//! Runs host-side checks (zero LLM calls) and live per-harness scenarios
//! through the real `acc_core::session::Session` + `Host` (local or SSH) stack.
//! Automatically saves full wire recordings (`in.ndjson`, `out.ndjson`,
//! `err.txt`, `events.ndjson`, `unrecognized.ndjson`, `spec.json`,
//! `transcript.json`, `failure.txt`) whenever a scenario fails so protocol
//! drift from harness updates can be diagnosed and turned straight into
//! `acc-core/tests/fixtures` regressions.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use acc_core::command::Command;
use acc_core::event::{Event, ItemKind};
use acc_core::harness::{Availability, Compat, Harness, Launcher};
use acc_core::session::LaunchRequest;
use acc_core::state::RunState;
use acc_ssh::{ManagedSession, PollResult, WireRecorder};
use clap::{Args, ValueEnum};
use serde::Serialize;

use crate::doctor::probe_harnesses;
use crate::host::{HostArgs, Target, now_ms, parse_harness, parse_kv, short_name};

mod host;
mod scenarios_advanced;
mod scenarios_core;

use host::run_host_scenario;
use scenarios_advanced::{
    sc_fork, sc_handoff, sc_http_mcp, sc_image, sc_interrupt, sc_plan_progress, sc_relayed, sc_resume,
    sc_revive, sc_session_mcp, sc_spend_cap, sc_subagent,
};
use scenarios_core::{
    sc_attach_replay_snapshot, sc_checkpoints, sc_options_refresh, sc_permission_deny, sc_prompt, sc_sandbox,
    sc_system_prompt, sc_tool_allow, sc_watch,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Tier {
    /// Host-only checks (probe, sandbox, worktree, loadout, policy settings, detached). Zero LLM calls.
    Host,
    /// Host checks + fast live smoke per harness (prompt, attach/replay/snapshot, refresh, watch).
    Quick,
    /// Quick + sandboxed turn, tool/policy allow, checkpoints, system prompt.
    Standard,
    /// Standard + permission deny, interrupt, resume, revive, session MCP, fork, handoff, subagent.
    Full,
}

#[derive(Debug, Clone, Args)]
pub struct TestArgs {
    /// Specific harness(es) to test (e.g. `codex pi opencode agy`). Omit with --all or --tier host.
    pub harnesses: Vec<String>,
    /// Test every harness currently installed on the target host.
    #[arg(long)]
    pub all: bool,
    /// Test tier preset.
    #[arg(long, value_enum, default_value_t = Tier::Quick)]
    pub tier: Tier,
    /// Run only named scenario(s) (comma-separated or repeatable; see --list).
    #[arg(long = "suite", value_name = "SCENARIO", value_delimiter = ',')]
    pub suites: Vec<String>,
    /// Skip host-tier checks when testing harnesses.
    #[arg(long)]
    pub skip_host: bool,
    /// Override model per harness (`HARNESS=MODEL`, e.g. `opencode=opencode/deepseek-v4.1-flash-free`).
    #[arg(long = "model", value_name = "HARNESS=MODEL")]
    pub models: Vec<String>,
    /// Override executable path per harness (`HARNESS=PATH`).
    #[arg(long = "program", value_name = "HARNESS=PATH")]
    pub programs: Vec<String>,
    /// Target harness for the `handoff` scenario (defaults to the next harness in the test list).
    #[arg(long, value_name = "HARNESS")]
    pub handoff_to: Option<String>,
    /// Per-scenario timeout in seconds.
    #[arg(long, default_value_t = 90)]
    pub timeout: u64,
    /// Directory where wire recordings are saved on failure (or always with --record-always).
    #[arg(long, value_name = "DIR")]
    pub record_dir: Option<String>,
    /// Keep wire recordings for passing scenarios too, not only failures.
    #[arg(long)]
    pub record_always: bool,
    /// Fail a scenario if ANY `Event::Unrecognized` is emitted (otherwise logged as a warning).
    #[arg(long)]
    pub strict: bool,
    /// Keep scratch git repos and sessions after the test run finishes.
    #[arg(long)]
    pub keep_workdir: bool,
    /// Print available scenarios and exit.
    #[arg(long)]
    pub list: bool,
    /// Emit a machine-readable JSON report.
    #[arg(long)]
    pub json: bool,

    #[command(flatten)]
    pub host: HostArgs,
}

const HOST_SCENARIOS: &[(&str, &str)] = &[
    ("host.probe", "Probe installed harnesses, versions and Compat"),
    ("host.sandbox", "Probe Seatbelt / bubblewrap support on host"),
    ("host.worktree", "Git worktree add, diff, merge, and discard"),
    (
        "host.loadout.skills",
        "Project skills store write, validate, list, link, unlink, adopt, remove",
    ),
    (
        "host.loadout.mcp",
        "Project MCP upsert, read, toggle, remove across dialects",
    ),
    (
        "host.policy.settings",
        "Merge permission policy rules into native harness settings files",
    ),
    (
        "host.detached",
        "Detached launch, write, read, attach replay, fan-in, stop, remove",
    ),
    (
        "host.accounts",
        "Account profile create, list, status probe, and remove (acc-accounts)",
    ),
];

const HARNESS_SCENARIOS: &[(&str, Tier, &str)] = &[
    (
        "prompt",
        Tier::Quick,
        "Launch, handshake, SessionStarted, streaming turn, TurnCompleted, Transcript",
    ),
    (
        "attach_replay_snapshot",
        Tier::Quick,
        "Attach from offset 0, verify replay parity, snapshot & restore",
    ),
    (
        "options_refresh",
        Tier::Quick,
        "Query options/commands and send Command::Refresh",
    ),
    (
        "watch",
        Tier::Quick,
        "Host watch follower records done and exited events in events.ndjson",
    ),
    (
        "sandbox",
        Tier::Standard,
        "Run turn under Seatbelt/bwrap Workspace sandbox",
    ),
    (
        "tool_allow",
        Tier::Standard,
        "Shell tool call auto-approved via live Policy + ItemDetail check",
    ),
    (
        "checkpoints",
        Tier::Standard,
        "Turn checkpoints list, diff, and rewind restore",
    ),
    (
        "system_prompt",
        Tier::Standard,
        "Appended system prompt honoured by the harness",
    ),
    (
        "plan_progress",
        Tier::Standard,
        "Launch with ask_for_plan and verify Session::progress() tracking",
    ),
    (
        "permission_deny",
        Tier::Full,
        "Shell tool call denied via live Policy without hanging",
    ),
    (
        "image",
        Tier::Full,
        "Inline base64 PNG image attachment and Transcript image ref",
    ),
    (
        "relayed",
        Tier::Full,
        "Command::relayed synthetic prompt delivery",
    ),
    (
        "spend_cap",
        Tier::Full,
        "Per-session spend cap flag (Claude USD / Copilot credits; rejected elsewhere)",
    ),
    (
        "http_mcp",
        Tier::Full,
        "Per-session HTTP MCP server with Authorization header (acc_http_ping)",
    ),
    (
        "interrupt",
        Tier::Full,
        "Interrupt slow command mid-turn and recover for follow-up turn",
    ),
    (
        "resume",
        Tier::Full,
        "Stop session and resume native_id preserving conversation memory",
    ),
    (
        "revive",
        Tier::Full,
        "SIGKILL harness (simulate reboot), detect Interrupted, revive under same id",
    ),
    (
        "session_mcp",
        Tier::Full,
        "Per-session stdio MCP server tool call (acc_ping)",
    ),
    (
        "fork",
        Tier::Full,
        "Command::Fork (in-protocol or Outbound::Relaunch)",
    ),
    (
        "handoff",
        Tier::Full,
        "Cross-harness Command::Handoff with primer continuity",
    ),
    (
        "subagent",
        Tier::Full,
        "Subagent invocation and Transcript::subagents() inspection",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone, Serialize)]
struct CaseReport {
    target: String,
    scenario: String,
    outcome: Outcome,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    unrecognized: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    recording: Option<String>,
}

#[derive(Debug, Serialize)]
struct FullReport {
    host: String,
    tier: String,
    strict: bool,
    installed: Vec<Availability>,
    passed: usize,
    failed: usize,
    skipped: usize,
    cases: Vec<CaseReport>,
}

pub(super) struct Ctx<'a> {
    pub(super) target: &'a Target,
    pub(super) scratch_root: String,
    pub(super) repo_dir: String,
    pub(super) mcp_script: String,
    models: HashMap<Harness, String>,
    programs: HashMap<Harness, String>,
    pub(super) timeout: Duration,
    record_base: PathBuf,
    record_always: bool,
    strict: bool,
    pub(super) keep_workdir: bool,
}

impl Ctx<'_> {
    fn launcher(&self, h: Harness) -> Option<Launcher> {
        self.programs.get(&h).map(|p| Launcher {
            prefix: Vec::new(),
            program: Some(p.clone()),
            args: Vec::new(),
        })
    }

    fn model(&self, h: Harness) -> Option<String> {
        self.models.get(&h).cloned()
    }

    pub(super) fn base_request(&self, h: Harness, cwd: &str) -> LaunchRequest {
        LaunchRequest {
            harness: Some(h),
            cwd: cwd.to_owned(),
            model: self.model(h),
            launcher: self.launcher(h),
            ..LaunchRequest::default()
        }
    }

    fn recorder_for(&self, target_name: &str, scenario: &str) -> Result<WireRecorder, String> {
        let dir = self.record_base.join(target_name).join(scenario);
        WireRecorder::create(&dir)
    }

    fn maybe_clean_recording(&self, dir: &Path, keep: bool) {
        if !keep && !self.record_always {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Minimal POSIX `sh` stdio JSON-RPC MCP server implementing one tool `acc_ping`
/// that returns `"ACC_MCP_PONG"`. Zero external dependencies.
const MOCK_MCP_SERVER_SH: &str = r#"#!/bin/sh
while IFS= read -r line; do
  [ -z "$line" ] && continue
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([^,}]*\).*/\1/p' | head -n 1)
  case "$line" in
    *'"method"'*'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"acc-test-mcp","version":"1.0.0"}}}\n' "${id:-1}"
      ;;
    *'"method"'*'"notifications/initialized"'*|*'"method"'*'"initialized"'*)
      ;;
    *'"method"'*'"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"acc_ping","description":"Returns ACC_MCP_PONG for ACC conformance testing.","inputSchema":{"type":"object","properties":{}}}]}}\n' "${id:-2}"
      ;;
    *'"method"'*'"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ACC_MCP_PONG"}]}}\n' "${id:-3}"
      ;;
    *'"method"'*'"ping"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "${id:-4}"
      ;;
    *)
      if [ -n "$id" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"method not found"}}\n' "$id"
      fi
      ;;
  esac
done
"#;

pub fn run(args: TestArgs) -> Result<ExitCode, String> {
    if args.list {
        println!("host scenarios (tier: host):");
        for (name, desc) in HOST_SCENARIOS {
            println!("  {:<26} {desc}", name);
        }
        println!("\nharness scenarios:");
        for (name, tier, desc) in HARNESS_SCENARIOS {
            println!(
                "  {:<26} [{:<8}] {desc}",
                name,
                format!("{tier:?}").to_lowercase()
            );
        }
        return Ok(ExitCode::SUCCESS);
    }

    let mut models = HashMap::new();
    for raw in &args.models {
        let (h, m) = parse_kv(raw)?;
        models.insert(parse_harness(&h)?, m);
    }
    let mut programs = HashMap::new();
    for raw in &args.programs {
        let (h, p) = parse_kv(raw)?;
        programs.insert(parse_harness(&h)?, p);
    }
    let handoff_override = match &args.handoff_to {
        Some(h) => Some(parse_harness(h)?),
        None => None,
    };

    let target = Target::connect(&args.host)?;
    let installed = probe_harnesses(&target)?;

    let harnesses: Vec<Harness> = if !args.harnesses.is_empty() {
        args.harnesses
            .iter()
            .map(|h| parse_harness(h))
            .collect::<Result<Vec<_>, _>>()?
    } else if args.all || args.tier != Tier::Host {
        installed.iter().map(|a| a.harness).collect()
    } else {
        Vec::new()
    };

    let run_id = format!("acc-test-{}-{}", std::process::id(), now_ms() % 100_000);
    let record_base = match &args.record_dir {
        Some(d) => PathBuf::from(d),
        None => std::env::temp_dir().join(&run_id),
    };

    // Provision an isolated scratch git repo and mock MCP script on the target host.
    let scratch_root = format!("/tmp/{run_id}");
    let repo_dir = format!("{scratch_root}/repo");
    let mcp_script = format!("{scratch_root}/mock-mcp.sh");
    let setup = format!(
        "set -e\n\
         mkdir -p {repo}\n\
         cd {repo}\n\
         git init -q -b main 2>/dev/null || git init -q\n\
         git config user.name 'ACC Test'\n\
         git config user.email 'acc-test@localhost'\n\
         printf 'initial\\n' > README.md\n\
         git add README.md\n\
         git commit -q -m 'initial'\n\
         cat > {mcp}\n\
         chmod +x {mcp}\n",
        repo = acc_core::shell::quote(&repo_dir),
        mcp = acc_core::shell::quote(&mcp_script),
    );
    target.exec_ok(&setup, MOCK_MCP_SERVER_SH.as_bytes())?;

    let ctx = Ctx {
        target: &target,
        scratch_root: scratch_root.clone(),
        repo_dir: repo_dir.clone(),
        mcp_script,
        models,
        programs,
        timeout: Duration::from_secs(args.timeout),
        record_base: record_base.clone(),
        record_always: args.record_always,
        strict: args.strict,
        keep_workdir: args.keep_workdir,
    };

    let want_scenario = |name: &str, tier: Tier| -> bool {
        if !args.suites.is_empty() {
            return args.suites.iter().any(|s| s == name || s == "all");
        }
        tier_rank(tier) <= tier_rank(args.tier)
    };

    let mut cases: Vec<CaseReport> = Vec::new();

    // 1. Host-tier scenarios (zero LLM calls).
    let run_host = !args.skip_host
        && (args.suites.is_empty()
            || args
                .suites
                .iter()
                .any(|s| s.starts_with("host.") || s == "host" || s == "all"));
    if run_host {
        for &(name, _) in HOST_SCENARIOS {
            if !args.suites.is_empty() && !args.suites.iter().any(|s| s == name || s == "host" || s == "all")
            {
                continue;
            }
            let start = Instant::now();
            let res = run_host_scenario(&ctx, name, &installed);
            let report = finish_case("host", name, start, res, 0, None);
            if !args.json {
                print_case(&report);
            }
            cases.push(report);
        }
    }

    // 2. Per-harness live scenarios.
    if args.tier != Tier::Host || !args.suites.is_empty() || !args.harnesses.is_empty() {
        for (idx, &h) in harnesses.iter().enumerate() {
            let av = installed.iter().find(|a| a.harness == h);
            let h_name = short_name(h);
            if av.is_none() && !ctx.programs.contains_key(&h) {
                let rep = CaseReport {
                    target: h_name,
                    scenario: "all".into(),
                    outcome: Outcome::Skip,
                    duration_ms: 0,
                    detail: Some(format!("{} not installed on host", h.program())),
                    unrecognized: 0,
                    recording: None,
                };
                if !args.json {
                    print_case(&rep);
                }
                cases.push(rep);
                continue;
            }
            if !args.json {
                let ver = av
                    .and_then(|a| a.version.as_deref())
                    .unwrap_or("(custom --program)");
                let compat = av.map_or(Compat::Unknown, |a| a.compat);
                println!("\n=== {} ({ver}, {compat:?}) ===", h.display_name());
            }

            let next_harness = handoff_override.or_else(|| {
                harnesses
                    .iter()
                    .cycle()
                    .skip(idx + 1)
                    .take(harnesses.len().saturating_sub(1))
                    .copied()
                    .find(|&other| other != h)
            });

            for &(name, tier, _) in HARNESS_SCENARIOS {
                if !want_scenario(name, tier) {
                    continue;
                }
                let start = Instant::now();
                let (outcome, unrecognized, rec_path) = run_harness_scenario(&ctx, h, name, next_harness, av);
                let report = finish_case(&h_name, name, start, outcome, unrecognized, rec_path);
                if !args.json {
                    print_case(&report);
                }
                cases.push(report);
            }
        }
    }

    if !ctx.keep_workdir {
        let _ = target.exec_raw(&format!("rm -rf {}", acc_core::shell::quote(&scratch_root)), b"");
    }

    let passed = cases.iter().filter(|c| c.outcome == Outcome::Pass).count();
    let failed = cases.iter().filter(|c| c.outcome == Outcome::Fail).count();
    let skipped = cases.iter().filter(|c| c.outcome == Outcome::Skip).count();

    if args.json {
        let report = FullReport {
            host: args.host.display_dest(),
            tier: format!("{:?}", args.tier).to_lowercase(),
            strict: args.strict,
            installed,
            passed,
            failed,
            skipped,
            cases,
        };
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    } else {
        println!("\nsummary: {passed} passed, {failed} failed, {skipped} skipped");
        if failed > 0 {
            println!("recordings saved under: {}", record_base.display());
        }
    }

    if failed > 0 {
        Ok(ExitCode::FAILURE)
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

fn tier_rank(t: Tier) -> u8 {
    match t {
        Tier::Host => 0,
        Tier::Quick => 1,
        Tier::Standard => 2,
        Tier::Full => 3,
    }
}

pub(super) enum CaseResult {
    Pass(Option<String>),
    Skip(String),
    Fail(String),
}

fn finish_case(
    target: &str,
    scenario: &str,
    start: Instant,
    res: CaseResult,
    unrecognized: usize,
    recording: Option<String>,
) -> CaseReport {
    let (outcome, detail) = match res {
        CaseResult::Pass(d) => (Outcome::Pass, d),
        CaseResult::Skip(d) => (Outcome::Skip, Some(d)),
        CaseResult::Fail(d) => (Outcome::Fail, Some(d)),
    };
    CaseReport {
        target: target.to_owned(),
        scenario: scenario.to_owned(),
        outcome,
        duration_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        detail,
        unrecognized,
        recording,
    }
}

fn print_case(c: &CaseReport) {
    let badge = match c.outcome {
        Outcome::Pass => "PASS",
        Outcome::Fail => "FAIL",
        Outcome::Skip => "SKIP",
    };
    let unrec = if c.unrecognized > 0 {
        format!(" [{} unrecognized]", c.unrecognized)
    } else {
        String::new()
    };
    let detail = c.detail.as_deref().map(|d| format!(" — {d}")).unwrap_or_default();
    println!(
        "  [{badge}] {:<12} {:<24} {:>5}ms{unrec}{detail}",
        c.target, c.scenario, c.duration_ms
    );
    if let Some(rec) = &c.recording {
        println!("         recording: {rec}");
    }
}

// ---- Per-harness live scenarios --------------------------------------------

fn run_harness_scenario(
    ctx: &Ctx<'_>,
    h: Harness,
    scenario: &str,
    next_harness: Option<Harness>,
    av: Option<&Availability>,
) -> (CaseResult, usize, Option<String>) {
    let h_name = short_name(h);
    let recorder = match ctx.recorder_for(&h_name, scenario) {
        Ok(r) => r,
        Err(e) => return (CaseResult::Fail(e), 0, None),
    };
    let rec_dir = recorder.dir().to_path_buf();

    let (mut result, unrec) = ctx.target.block_on(async {
        match scenario {
            "prompt" => sc_prompt(ctx, h, recorder).await,
            "attach_replay_snapshot" => sc_attach_replay_snapshot(ctx, h, recorder).await,
            "options_refresh" => sc_options_refresh(ctx, h, recorder).await,
            "watch" => sc_watch(ctx, h, recorder).await,
            "sandbox" => sc_sandbox(ctx, h, recorder).await,
            "tool_allow" => sc_tool_allow(ctx, h, recorder).await,
            "checkpoints" => sc_checkpoints(ctx, h, recorder).await,
            "system_prompt" => sc_system_prompt(ctx, h, recorder).await,
            "plan_progress" => sc_plan_progress(ctx, h, recorder).await,
            "permission_deny" => sc_permission_deny(ctx, h, recorder).await,
            "image" => sc_image(ctx, h, recorder).await,
            "relayed" => sc_relayed(ctx, h, recorder).await,
            "spend_cap" => sc_spend_cap(ctx, h, recorder).await,
            "http_mcp" => sc_http_mcp(ctx, h, recorder).await,
            "interrupt" => sc_interrupt(ctx, h, recorder).await,
            "resume" => sc_resume(ctx, h, recorder).await,
            "revive" => sc_revive(ctx, h, recorder).await,
            "session_mcp" => sc_session_mcp(ctx, h, recorder).await,
            "fork" => sc_fork(ctx, h, recorder).await,
            "handoff" => sc_handoff(ctx, h, next_harness, recorder).await,
            "subagent" => sc_subagent(ctx, h, recorder).await,
            other => (CaseResult::Fail(format!("unknown scenario {other:?}")), 0),
        }
    });

    if ctx.strict && unrec > 0 && matches!(result, CaseResult::Pass(_)) {
        result = CaseResult::Fail(format!(
            "{unrec} Event::Unrecognized frame(s) under --strict (see unrecognized.ndjson)"
        ));
    }

    let failed = matches!(result, CaseResult::Fail(_));
    if failed {
        let ver = av.and_then(|a| a.version.as_deref()).unwrap_or("unknown");
        let compat = av.map(|a| a.compat);
        let msg = match &result {
            CaseResult::Fail(m) => m.as_str(),
            _ => "",
        };
        let _ = std::fs::write(
            rec_dir.join("failure.txt"),
            format!(
                "harness: {} ({ver}, {compat:?})\nscenario: {scenario}\nunrecognized: {unrec}\nerror: {msg}\n",
                h.display_name()
            ),
        );
    }
    let kept = failed || ctx.record_always;
    ctx.maybe_clean_recording(&rec_dir, kept);
    let rec_path = kept.then(|| rec_dir.display().to_string());
    (result, unrec, rec_path)
}

/// Waits until the harness is ready to accept prompts.
///
/// Most harnesses emit `Event::SessionStarted` during handshake; Claude Code
/// (`-p --input-format stream-json`) finishes `initialize` in `RunState::Idle`
/// and only emits `system/init` (`SessionStarted`) after the first user prompt
/// arrives, so `Idle` counts as ready for Claude.
pub(super) async fn wait_started(
    m: &mut ManagedSession,
    timeout: Duration,
) -> Result<Option<String>, String> {
    if let Some(id) = m.session().spec().native_id.clone() {
        return Ok(Some(id));
    }
    let prompt_before_init = m.session().harness() == Harness::Claude;
    if prompt_before_init && matches!(m.session().state().map(|s| &s.state), Some(RunState::Idle)) {
        return Ok(m.session().spec().native_id.clone());
    }
    let dl = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < dl {
        let rem = dl.saturating_duration_since(tokio::time::Instant::now());
        match m.next(Some(rem)).await? {
            PollResult::Updates(updates) => {
                for u in updates {
                    if let Event::SessionStarted { native_id, .. } = u.event {
                        return Ok(Some(native_id));
                    }
                    if let Event::StateChanged(s) = &u.event {
                        if prompt_before_init && s.state == RunState::Idle {
                            return Ok(m.session().spec().native_id.clone());
                        }
                        if s.state == RunState::Error {
                            return Err(format!(
                                "session entered Error before starting: {}",
                                s.message.as_deref().unwrap_or("(no message)")
                            ));
                        }
                    }
                }
            }
            PollResult::Exited(code, _) => {
                let err = m.read_stderr().await;
                return Err(format!(
                    "exited ({code:?}) before session was ready; stderr: {}",
                    err.trim()
                ));
            }
            PollResult::TimedOut => break,
        }
    }
    let err = m.read_stderr().await;
    Err(format!(
        "timed out waiting for session to become ready; stderr: {}",
        err.trim()
    ))
}

/// Sends a prompt and collects assistant text until `TurnCompleted`.
pub(super) async fn run_turn(
    m: &mut ManagedSession,
    prompt: &str,
    timeout: Duration,
) -> Result<(String, Vec<Event>), String> {
    let (mut immediate, _) = m.send(Command::prompt(prompt)).await?;
    let mut events: Vec<Event> = immediate.drain(..).map(|u| u.event).collect();
    let mut text = String::new();
    let dl = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < dl {
        let rem = dl.saturating_duration_since(tokio::time::Instant::now());
        match m.next(Some(rem)).await? {
            PollResult::Updates(updates) => {
                for u in updates {
                    if let Event::ItemDelta { id, text: chunk } = &u.event
                        && m.session()
                            .transcript()
                            .get(id)
                            .is_none_or(|i| i.kind == ItemKind::AgentMessage)
                    {
                        text.push_str(chunk);
                    }
                    let done = !u.replay && matches!(u.event, Event::TurnCompleted);
                    events.push(u.event);
                    if done {
                        // Also check transcript in case the harness sent message text only on completion.
                        if text.trim().is_empty()
                            && let Some(last) = m
                                .session()
                                .transcript()
                                .items()
                                .iter()
                                .rev()
                                .find(|i| i.kind == ItemKind::AgentMessage && !i.text.trim().is_empty())
                        {
                            text = last.text.clone();
                        }
                        return Ok((text, events));
                    }
                }
            }
            PollResult::Exited(code, updates) => {
                events.extend(updates.into_iter().map(|u| u.event));
                let err = m.read_stderr().await;
                return Err(format!("exited ({code:?}) mid-turn; stderr: {}", err.trim()));
            }
            PollResult::TimedOut => break,
        }
    }
    let err = m.read_stderr().await;
    let state = m.session().state().map(|s| format!("{:?}", s.state));
    Err(format!(
        "timed out waiting for TurnCompleted (state={state:?}, text={text:?}); stderr: {}",
        err.trim()
    ))
}

pub(super) async fn cleanup_session(ctx: &Ctx<'_>, m: &mut ManagedSession) {
    m.capture_stderr_to_recorder().await;
    if !ctx.keep_workdir {
        let _ = m.remove().await;
    } else {
        let _ = m.stop().await;
    }
}
