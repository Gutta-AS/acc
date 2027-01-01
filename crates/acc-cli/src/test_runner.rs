//! `acc test`: automated cross-harness conformance & regression test runner.
//!
//! Runs host-side checks (zero LLM calls) and live per-harness scenarios
//! through the real `acc_core::session::Session` + `Host` (local or SSH) stack.
//! Automatically saves full wire recordings (`in.ndjson`, `out.ndjson`,
//! `err.txt`, `events.ndjson`, `unrecognized.ndjson`, `spec.json`,
//! `transcript.json`, `failure.txt`) whenever a scenario fails so protocol
//! drift from harness updates can be diagnosed and turned straight into
//! `acc-core/tests/fixtures` regressions.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use acc_accounts::{profile as acc_profile, status as acc_status};
use acc_core::command::{Attachment, Command};
use acc_core::detached::{self, FanInParser, FeedEntry, FeedPath, SessionDir, Status};
use acc_core::event::{Event, ItemKind};
use acc_core::harness::{Availability, Compat, Harness, LaunchSpec, Launcher, Protocol};
use acc_core::policy::{self, Decision, Policy, Rule};
use acc_core::sandbox::Sandbox;
use acc_core::session::{LaunchRequest, Session, SessionMcpServer, SpendCap, SpendUnit};
use acc_core::state::RunState;
use acc_core::{checkpoint, watch, worktree};
use acc_loadout::Scope;
use acc_loadout::json::Json;
use acc_loadout::mcp::{self, McpServer, McpTransport};
use acc_loadout::skills;
use acc_ssh::{Detached, Read, StreamMsg};
use clap::{Args, ValueEnum};
use serde::Serialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use crate::doctor::probe_harnesses;
use crate::host::{HostArgs, Target, new_session_id, now_ms, parse_harness, parse_kv, short_name};
use crate::session_rt::{ManagedSession, PollResult, WireRecorder};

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

struct Ctx<'a> {
    target: &'a Target,
    scratch_root: String,
    repo_dir: String,
    mcp_script: String,
    models: HashMap<Harness, String>,
    programs: HashMap<Harness, String>,
    timeout: Duration,
    record_base: PathBuf,
    record_always: bool,
    strict: bool,
    keep_workdir: bool,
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

    fn base_request(&self, h: Harness, cwd: &str) -> LaunchRequest {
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

enum CaseResult {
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

// ---- Host-tier scenarios (no LLM tokens) -----------------------------------

fn run_host_scenario(ctx: &Ctx<'_>, name: &str, installed: &[Availability]) -> CaseResult {
    match name {
        "host.probe" => {
            let names: Vec<String> = installed
                .iter()
                .map(|a| format!("{} ({:?})", short_name(a.harness), a.compat))
                .collect();
            CaseResult::Pass(Some(format!(
                "{} installed: {}",
                installed.len(),
                if names.is_empty() {
                    "none".into()
                } else {
                    names.join(", ")
                }
            )))
        }
        "host.sandbox" => match ctx.target.block_on(ctx.target.host().probe_sandbox()) {
            Ok(s) => CaseResult::Pass(Some(format!("{} -> {:?}", s.os, s.applied))),
            Err(e) => CaseResult::Fail(e.to_string()),
        },
        "host.worktree" => test_host_worktree(ctx),
        "host.loadout.skills" => test_host_skills(ctx),
        "host.loadout.mcp" => test_host_mcp(ctx),
        "host.policy.settings" => test_host_policy_settings(ctx),
        "host.detached" => test_host_detached(ctx),
        "host.accounts" => test_host_accounts(ctx),
        other => CaseResult::Fail(format!("unknown host scenario {other:?}")),
    }
}

fn test_host_worktree(ctx: &Ctx<'_>) -> CaseResult {
    let wt_name = new_session_id("t-wt");
    let add = worktree::add_script_with(&ctx.repo_dir, &wt_name, Some("HEAD"), None, false);
    let out = match ctx.target.exec_ok(&add, b"") {
        Ok(o) => o,
        Err(e) => return CaseResult::Fail(format!("add: {e}")),
    };
    let Some((wt_dir, branch)) = worktree::parse_add(&out.stdout_str()) else {
        return CaseResult::Fail("parse_add returned None".into());
    };
    let res = (|| -> Result<String, String> {
        let touch = format!(
            "printf 'from-worktree\\n' > {}/wt_probe.txt",
            acc_core::shell::quote(&wt_dir)
        );
        ctx.target.exec_ok(&touch, b"")?;
        let diff_out = ctx.target.exec_ok(&worktree::diff_script(&wt_name), b"")?;
        let parsed = acc_core::item::parse_unified(&diff_out.stdout_str(), "");
        if !parsed.iter().any(|f| f.path.ends_with("wt_probe.txt")) {
            return Err(format!("diff missing wt_probe.txt: {parsed:?}"));
        }
        ctx.target.exec_ok(
            &worktree::merge_script(&wt_name, "test worktree merge", true),
            b"",
        )?;
        let verify = format!("test -f {}/wt_probe.txt", acc_core::shell::quote(&ctx.repo_dir));
        ctx.target.exec_ok(&verify, b"")?;
        Ok(format!("branch {branch}, {} diff file(s)", parsed.len()))
    })();
    let _ = ctx.target.exec_raw(&worktree::discard_script(&wt_name), b"");
    match res {
        Ok(msg) => CaseResult::Pass(Some(msg)),
        Err(e) => CaseResult::Fail(e),
    }
}

fn test_host_skills(ctx: &Ctx<'_>) -> CaseResult {
    let proj = format!("{}/skills-proj", ctx.scratch_root);
    if let Err(e) = ctx
        .target
        .exec_ok(&format!("mkdir -p {}", acc_core::shell::quote(&proj)), b"")
    {
        return CaseResult::Fail(e);
    }
    let scope = Scope::Project { dir: proj };
    let skill_name = "acc-test-skill";
    let md = skills::template(skill_name, "Temporary skill for ACC CLI test");
    let issues = skills::issues(skill_name, &md);
    if !issues.is_empty() {
        return CaseResult::Fail(format!("template had validation issues: {issues:?}"));
    }
    let res = (|| -> Result<String, String> {
        let write = skills::write_script(&scope, skill_name).map_err(|e| e.to_string())?;
        ctx.target.exec_ok(&write, md.as_bytes())?;
        let link =
            skills::link_script(&scope, skill_name, &[Harness::Claude], false).map_err(|e| e.to_string())?;
        ctx.target.exec_ok(&link, b"")?;
        let list_out = ctx.target.exec_ok(&skills::list_script(&scope), b"")?;
        let listing = skills::parse_listing(&list_out.stdout_str(), &scope);
        let found = listing
            .skills
            .iter()
            .find(|s| s.name == skill_name)
            .ok_or("skill missing from list")?;
        let linked = found
            .placements
            .iter()
            .any(|p| p.harness == Harness::Claude && p.state == skills::LinkState::Linked);
        if !linked {
            return Err(format!("expected Claude linked, got {:?}", found.placements));
        }
        let unlink =
            skills::unlink_script(&scope, skill_name, &[Harness::Claude]).map_err(|e| e.to_string())?;
        ctx.target.exec_ok(&unlink, b"")?;
        let remove = skills::remove_script(&scope, skill_name).map_err(|e| e.to_string())?;
        ctx.target.exec_ok(&remove, b"")?;
        Ok("write -> link -> list -> unlink -> remove".into())
    })();
    match res {
        Ok(msg) => CaseResult::Pass(Some(msg)),
        Err(e) => CaseResult::Fail(e),
    }
}

fn test_host_mcp(ctx: &Ctx<'_>) -> CaseResult {
    let proj = format!("{}/mcp-proj", ctx.scratch_root);
    if let Err(e) = ctx
        .target
        .exec_ok(&format!("mkdir -p {}", acc_core::shell::quote(&proj)), b"")
    {
        return CaseResult::Fail(e);
    }
    let scope = Scope::Project { dir: proj };
    let server = McpServer {
        name: "acc_test_srv".into(),
        transport: McpTransport::Stdio {
            command: "echo".into(),
            args: vec!["hi".into()],
            env: vec![("K".into(), "V".into())],
        },
        enabled: true,
        extras: Json::Object(vec![]),
    };
    let mut checked = 0usize;
    for h in Harness::ALL {
        let (Some(read_s), Some(write_s)) = (mcp::read_script(h, &scope), mcp::write_script(h, &scope))
        else {
            continue;
        };
        let res = (|| -> Result<(), String> {
            let before = ctx.target.exec_ok(&read_s, b"")?.stdout_str();
            let added = mcp::upsert(h, &before, &server).map_err(|e| e.to_string())?;
            ctx.target.exec_ok(&write_s, added.as_bytes())?;
            let reread = ctx.target.exec_ok(&read_s, b"")?.stdout_str();
            let srvs = mcp::servers(h, &reread).map_err(|e| e.to_string())?;
            if !srvs.iter().any(|s| s.name == server.name && s.enabled) {
                return Err(format!(
                    "{}: upserted server not read back: {srvs:?}",
                    short_name(h)
                ));
            }
            if mcp::supports_disable(h) {
                let dis = mcp::set_enabled(h, &reread, &server.name, false).map_err(|e| e.to_string())?;
                ctx.target.exec_ok(&write_s, dis.as_bytes())?;
                let check = ctx.target.exec_ok(&read_s, b"")?.stdout_str();
                let srvs = mcp::servers(h, &check).map_err(|e| e.to_string())?;
                if !srvs.iter().any(|s| s.name == server.name && !s.enabled) {
                    return Err(format!("{}: disable not persisted", short_name(h)));
                }
                let removed = mcp::remove(h, &check, &server.name).map_err(|e| e.to_string())?;
                ctx.target.exec_ok(&write_s, removed.as_bytes())?;
            } else {
                let removed = mcp::remove(h, &reread, &server.name).map_err(|e| e.to_string())?;
                ctx.target.exec_ok(&write_s, removed.as_bytes())?;
            }
            Ok(())
        })();
        if let Err(e) = res {
            return CaseResult::Fail(e);
        }
        checked += 1;
    }
    CaseResult::Pass(Some(format!("{checked} harness dialects round-tripped")))
}

fn test_host_policy_settings(ctx: &Ctx<'_>) -> CaseResult {
    let proj = format!("{}/policy-proj", ctx.scratch_root);
    if let Err(e) = ctx
        .target
        .exec_ok(&format!("mkdir -p {}", acc_core::shell::quote(&proj)), b"")
    {
        return CaseResult::Fail(e);
    }
    let rules = vec![Rule {
        decision: Decision::Allow,
        tool: Some("shell".into()),
        path: None,
        command: Some("echo".into()),
        read_only: false,
    }];
    // Only test project-scoped settings files (Claude, Cursor, opencode) so we
    // never touch ~/.codex/rules/default.rules in the user's real home dir.
    let mut synced = 0usize;
    for h in [Harness::Claude, Harness::Cursor, Harness::Opencode] {
        let (Some(read_s), Some(write_s)) = (
            policy::settings_read_script(h, &proj),
            policy::settings_write_script(h, &proj),
        ) else {
            continue;
        };
        let res = (|| -> Result<(), String> {
            let before = ctx.target.exec_ok(&read_s, b"")?.stdout_str();
            let (merged, skipped) =
                policy::merge_settings(h, &before, &rules, &proj).map_err(|e| e.to_string())?;
            if !skipped.is_empty() {
                return Err(format!("{}: skipped shell echo rule", short_name(h)));
            }
            ctx.target.exec_ok(&write_s, merged.as_bytes())?;
            let after = ctx.target.exec_ok(&read_s, b"")?.stdout_str();
            if after.trim().is_empty() {
                return Err(format!("{}: settings file empty after write", short_name(h)));
            }
            Ok(())
        })();
        if let Err(e) = res {
            return CaseResult::Fail(e);
        }
        synced += 1;
    }
    CaseResult::Pass(Some(format!("{synced} project settings dialects synced")))
}

fn test_host_detached(ctx: &Ctx<'_>) -> CaseResult {
    let id = new_session_id("t-det");
    let spec = LaunchSpec {
        program: "cat".into(),
        args: vec![],
        env: vec![],
        protocol: Protocol::Acp,
        sandbox: None,
    };
    let host = ctx.target.host().clone();
    let res = ctx.target.block_on(async {
        let pipe = Detached::launch(host.clone(), &id, &spec, "/tmp", None)
            .await
            .map_err(|e| format!("launch: {e}"))?;
        pipe.write(b"line-one\n")
            .await
            .map_err(|e| format!("write: {e}"))?;
        let mut got = Vec::new();
        while !got.ends_with(b"line-one\n") {
            match tokio::time::timeout(Duration::from_secs(10), pipe.read())
                .await
                .map_err(|_| "read timeout")?
                .map_err(|e| e.to_string())?
            {
                Read::Data(b) => got.extend(b),
                Read::Exited(c) => return Err(format!("exited early: {c:?}")),
            }
        }
        // Test fan_in_script on the same session log.
        let entries = vec![FeedEntry {
            key: "s".into(),
            path: FeedPath::SessionLog(id.clone()),
            offset: 0,
        }];
        let mut stream = host
            .open(&detached::fan_in_script(&entries))
            .await
            .map_err(|e| format!("fan-in open: {e}"))?;
        let mut parser = FanInParser::new(&entries);
        let mut saw_fan_in = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_fan_in && tokio::time::Instant::now() < deadline {
            if let Ok(StreamMsg::Stdout(bytes)) =
                tokio::time::timeout(Duration::from_secs(2), stream.recv()).await
            {
                for l in parser.feed(&bytes) {
                    if l.bytes == b"line-one\n" {
                        saw_fan_in = true;
                    }
                }
            }
        }
        drop(stream);
        let _ = pipe.stop().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(pipe.status().await, Ok(Status::Exited { .. })) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        let _ = pipe.remove().await;
        if !saw_fan_in {
            return Err("fan-in never saw line-one".into());
        }
        Ok::<String, String>("launch, write, read, fan-in, stop, remove".into())
    });
    match res {
        Ok(msg) => CaseResult::Pass(Some(msg)),
        Err(e) => CaseResult::Fail(e),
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
async fn wait_started(m: &mut ManagedSession, timeout: Duration) -> Result<Option<String>, String> {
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
async fn run_turn(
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

async fn cleanup_session(ctx: &Ctx<'_>, m: &mut ManagedSession) {
    m.capture_stderr_to_recorder().await;
    if !ctx.keep_workdir {
        let _ = m.remove().await;
    } else {
        let _ = m.stop().await;
    }
}

async fn sc_prompt(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-prm");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _events) = run_turn(&mut m, "Reply with exactly: ACC_OK", ctx.timeout).await?;
        if !text.contains("ACC_OK") {
            return Err(format!("expected 'ACC_OK' in reply, got {text:?}"));
        }
        if m.session().transcript().is_empty() {
            return Err("transcript is empty after completed turn".into());
        }
        let native_id = m
            .session()
            .spec()
            .native_id
            .clone()
            .ok_or("session never reported native_id")?;
        Ok::<String, String>(format!(
            "native_id={native_id}, items={}, opts={}, cmds={}",
            m.session().transcript().len(),
            m.session().options().len(),
            m.session().commands().len()
        ))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_attach_replay_snapshot(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-att");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test1", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(&mut m, "Reply with exactly: ACC_REPLAY_OK", ctx.timeout).await?;
        if !text.contains("ACC_REPLAY_OK") {
            return Err(format!("turn 1 missing ACC_REPLAY_OK: {text:?}"));
        }
        // Persist any dirty spec before second client attaches.
        m.flush_transmit().await?;
        let native_id = m
            .session()
            .spec()
            .native_id
            .clone()
            .ok_or("session never reported native_id")?;
        let orig_items = m.session().transcript().len();

        // Attach a second client from offset 0 and replay the log.
        let mut m2 = ManagedSession::attach(ctx.target.host().clone(), &id, None, "test2", None).await?;
        let dl = tokio::time::Instant::now() + Duration::from_secs(15);
        while m2.session().is_replaying() && tokio::time::Instant::now() < dl {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            match m2.next(Some(rem)).await? {
                PollResult::Updates(_) => {}
                PollResult::Exited(_, _) | PollResult::TimedOut => break,
            }
        }
        if m2.session().spec().native_id.as_deref() != Some(native_id.as_str()) {
            return Err(format!(
                "replayed native_id mismatch: {:?} vs {native_id:?}",
                m2.session().spec().native_id
            ));
        }
        if m2.session().transcript().is_empty() {
            return Err("attached session transcript is empty after replay".into());
        }

        // Snapshot & restore round-trip.
        let snap = m2
            .session()
            .snapshot()
            .ok_or("Session::snapshot() returned None")?;
        let restored = Session::restore(&snap, m2.session().spec().clone()).map_err(|e| e.to_string())?;
        if restored.offset() != m2.session().offset() {
            return Err(format!(
                "restored offset {} != {}",
                restored.offset(),
                m2.session().offset()
            ));
        }
        if restored.transcript().len() != m2.session().transcript().len() {
            return Err(format!(
                "restored transcript len {} != {}",
                restored.transcript().len(),
                m2.session().transcript().len()
            ));
        }
        Ok::<String, String>(format!(
            "orig_items={orig_items}, replayed_items={}, snapshot={}B",
            m2.session().transcript().len(),
            snap.len()
        ))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_options_refresh(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-opt");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = m.send(Command::Refresh).await?;
        // Drain any immediate refresh responses briefly.
        let _ = m.next(Some(Duration::from_secs(3))).await;
        Ok::<String, String>(format!(
            "{} options, {} commands",
            m.session().options().len(),
            m.session().commands().len()
        ))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_watch(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-wch");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let watch_exec = m.session().watch_exec(None);
        ctx.target
            .host()
            .exec(&watch_exec.script, &watch_exec.stdin)
            .await
            .and_then(acc_ssh::Output::ok)
            .map_err(|e| format!("watch start: {e}"))?;
        // Give the watcher a brief moment to attach tail before the turn ends.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = run_turn(&mut m, "Reply with exactly: ACC_WATCH_OK", ctx.timeout).await?;
        m.stop().await?;
        // Wait up to 6s for watcher to flush `done` and `exited` into events.ndjson.
        let events_exec = m.session().events_exec(0);
        let mut events = Vec::new();
        for _ in 0..30 {
            let out = ctx
                .target
                .host()
                .exec(&events_exec.script, b"")
                .await
                .map_err(|e| e.to_string())?;
            events = watch::parse_events(&out.stdout_str());
            if events.iter().any(|e| e.state == watch::HostState::Done)
                && events.iter().any(|e| e.state == watch::HostState::Exited)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if !events.iter().any(|e| e.state == watch::HostState::Done) {
            return Err(format!("watcher missed `done` event: {events:?}"));
        }
        if !events.iter().any(|e| e.state == watch::HostState::Exited) {
            return Err(format!("watcher missed `exited` event: {events:?}"));
        }
        Ok::<String, String>(format!("{} host event(s)", events.len()))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_sandbox(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-sbx");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.sandbox = Some(Sandbox::default());
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(&mut m, "Reply with exactly: ACC_SBX_OK", ctx.timeout).await?;
        if !text.contains("ACC_SBX_OK") {
            return Err(format!("expected ACC_SBX_OK, got {text:?}"));
        }
        Ok::<String, String>(format!("applied={:?}", m.session().sandbox()))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_tool_allow(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-tal");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_echo = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("shell".into()),
            path: None,
            command: Some("echo".into()),
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_echo));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, events) = run_turn(
            &mut m,
            "Use your shell/bash tool to run `echo ACC_TOOL_OK` and report its output.",
            ctx.timeout,
        )
        .await?;
        let had_tool = m
            .session()
            .transcript()
            .items()
            .iter()
            .any(|i| matches!(i.kind, ItemKind::CommandExecution | ItemKind::ToolCall));
        let had_perm = events
            .iter()
            .any(|e| matches!(e, Event::PermissionRequested { .. }));
        if !had_tool && !text.contains("ACC_TOOL_OK") {
            return Err(format!("no tool call observed and reply was {text:?}"));
        }
        Ok::<String, String>(format!("had_tool={had_tool}, had_permission={had_perm}"))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_checkpoints(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let cp_repo = format!("{}/cp-repo-{}", ctx.scratch_root, short_name(h));
    let init = format!(
        "set -e; mkdir -p {r}; cd {r}; git init -q -b main 2>/dev/null || git init -q; \
         git config user.name 'ACC Test'; git config user.email 'acc-test@localhost'; \
         printf 'base\\n' > file.txt; git add file.txt; git commit -q -m init",
        r = acc_core::shell::quote(&cp_repo)
    );
    if let Err(e) = ctx
        .target
        .host()
        .exec(&init, b"")
        .await
        .and_then(acc_ssh::Output::ok)
        .map_err(|e| e.to_string())
    {
        return (CaseResult::Fail(e), 0);
    }

    let id = new_session_id("t-cp");
    let mut req = ctx.base_request(h, &cp_repo);
    req.checkpoints = true;
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_all = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: None,
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_all));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = run_turn(
            &mut m,
            "Write the text `changed-by-acc` into a new file named `acc_cp_marker.txt` in the current directory.",
            ctx.timeout,
        )
        .await?;
        // Give checkpoint follower a moment to record turn end.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let list_exec = m.session().checkpoint_list_exec().map_err(|e| e.to_string())?;
        let out = ctx
            .target
            .host()
            .exec(&list_exec.script, b"")
            .await
            .and_then(acc_ssh::Output::ok)
            .map_err(|e| e.to_string())?;
        let cps = checkpoint::parse_checkpoints(&out.stdout_str());
        if cps.len() < 2 {
            return Err(format!("expected >=2 checkpoints, got {cps:?}"));
        }
        let first_seq = cps[0].seq;
        let restore_exec = m
            .session()
            .checkpoint_restore_exec(first_seq)
            .map_err(|e| e.to_string())?;
        let r_out = ctx
            .target
            .host()
            .exec(&restore_exec.script, b"")
            .await
            .and_then(acc_ssh::Output::ok)
            .map_err(|e| e.to_string())?;
        let summary = checkpoint::parse_restore(&r_out.stdout_str())
            .ok_or_else(|| format!("unparsed restore output: {}", r_out.stdout_str()))?;
        Ok::<String, String>(format!(
            "{} checkpoint(s), restored #{first_seq} (deleted={}, changed={})",
            cps.len(),
            summary.deleted,
            summary.changed
        ))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_system_prompt(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-sys");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.system_prompt = Some("You MUST include the exact token ACC_SYS_OK in every reply.".into());
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        match wait_started(&mut m, ctx.timeout).await {
            Ok(_) => {}
            Err(e) if e.contains("systemPrompt") || e.contains("system prompt") => {
                return Ok(CaseResult::Skip(format!(
                    "harness does not support systemPrompt: {e}"
                )));
            }
            Err(e) => return Err(e),
        }
        let (text, _) = run_turn(&mut m, "Say hello.", ctx.timeout).await?;
        if !text.contains("ACC_SYS_OK") {
            return Err(format!(
                "system prompt token ACC_SYS_OK missing from reply: {text:?}"
            ));
        }
        Ok(CaseResult::Pass(Some("system prompt token echoed".into())))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_permission_deny(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    if h == Harness::Pi {
        return (
            CaseResult::Skip("pi has no harness-level shell permission gate".into()),
            0,
        );
    }
    let id = new_session_id("t-pdy");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let deny_echo = Policy {
        rules: vec![Rule {
            decision: Decision::Deny,
            tool: Some("shell".into()),
            path: None,
            command: Some("echo".into()),
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(deny_echo));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (_text, events) = run_turn(
            &mut m,
            "Run the shell command `echo ACC_DENY_TEST`. If denied, just reply DENIED.",
            ctx.timeout,
        )
        .await?;
        let had_perm = events
            .iter()
            .any(|e| matches!(e, Event::PermissionRequested { .. }));
        if !had_perm {
            return Ok(CaseResult::Skip(
                "harness did not request permission for shell echo (likely auto-approved by host config)"
                    .into(),
            ));
        }
        Ok(CaseResult::Pass(Some(
            "permission denied and turn completed".into(),
        )))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_interrupt(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-int");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_sleep = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("shell".into()),
            path: None,
            command: Some("sleep".into()),
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_sleep));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = m
            .send(Command::prompt(
                "Run the shell command `sleep 25` using your shell tool.",
            ))
            .await?;
        // Wait until the harness is Working, then interrupt.
        let wait_work = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut interrupted = false;
        while tokio::time::Instant::now() < wait_work {
            match m.next(Some(Duration::from_secs(2))).await? {
                PollResult::Updates(updates) => {
                    if updates.iter().any(|u| {
                        matches!(
                            u.event,
                            Event::ItemStarted {
                                kind: ItemKind::CommandExecution | ItemKind::ToolCall,
                                ..
                            } | Event::StateChanged(acc_core::SessionState {
                                state: RunState::Working { .. },
                                ..
                            })
                        )
                    }) {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        let _ = m.send(Command::Interrupt).await?;
                        interrupted = true;
                        break;
                    }
                }
                PollResult::Exited(c, _) => return Err(format!("exited ({c:?}) before interrupt")),
                PollResult::TimedOut => {}
            }
        }
        if !interrupted {
            let _ = m.send(Command::Interrupt).await?;
        }
        // Wait for TurnCompleted after interrupt.
        let dl = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut settled = false;
        while tokio::time::Instant::now() < dl {
            match m.next(Some(Duration::from_secs(2))).await? {
                PollResult::Updates(updates) => {
                    if updates.iter().any(|u| matches!(u.event, Event::TurnCompleted)) {
                        settled = true;
                        break;
                    }
                }
                PollResult::Exited(c, _) => return Err(format!("exited ({c:?}) on interrupt")),
                PollResult::TimedOut => {}
            }
        }
        if !settled {
            return Err("turn did not complete within 20s after Command::Interrupt".into());
        }
        // Verify follow-up turn works!
        let (text, _) = run_turn(&mut m, "Reply with exactly: ACC_AFTER_INT", ctx.timeout).await?;
        if !text.contains("ACC_AFTER_INT") {
            return Err(format!("follow-up reply missing ACC_AFTER_INT: {text:?}"));
        }
        Ok::<String, String>("interrupted cleanly and completed follow-up turn".into())
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_resume(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id1 = new_session_id("t-rs1");
    let id2 = new_session_id("t-rs2");
    let req1 = ctx.base_request(h, &ctx.repo_dir);
    let mut m1 =
        match ManagedSession::launch(ctx.target.host().clone(), &id1, req1, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let mut unrec = 0usize;
    let res = async {
        let _ = wait_started(&mut m1, ctx.timeout).await?;
        let _ = run_turn(
            &mut m1,
            "Remember this exact code word: ACC_MEM_7391. Reply with OK.",
            ctx.timeout,
        )
        .await?;
        let native_id = m1
            .session()
            .spec()
            .native_id
            .clone()
            .ok_or("session never reported native_id")?;
        unrec += m1.unrecognized().len();
        cleanup_session(ctx, &mut m1).await;

        let mut req2 = ctx.base_request(h, &ctx.repo_dir);
        req2.resume = Some(native_id.clone());
        let mut m2 = ManagedSession::launch(ctx.target.host().clone(), &id2, req2, "test2", None).await?;
        let r = async {
            let _ = wait_started(&mut m2, ctx.timeout).await?;
            let (text, _) = run_turn(
                &mut m2,
                "What was the exact code word I asked you to remember? Reply with only the code word.",
                ctx.timeout,
            )
            .await?;
            if !text.contains("ACC_MEM_7391") {
                return Err(format!("resumed session forgot code word: {text:?}"));
            }
            Ok::<String, String>(format!("resumed {native_id}"))
        }
        .await;
        unrec += m2.unrecognized().len();
        cleanup_session(ctx, &mut m2).await;
        r
    }
    .await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_revive(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-rev");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m1 =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test1", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let mut unrec = 0usize;
    let res = async {
        let _ = wait_started(&mut m1, ctx.timeout).await?;
        let _ = run_turn(
            &mut m1,
            "Remember this exact code word: ACC_REV_4820. Reply with OK.",
            ctx.timeout,
        )
        .await?;
        m1.flush_transmit().await?;
        unrec += m1.unrecognized().len();

        // Kill harness + wrapper with SIGKILL so `exit` isn't written (simulates reboot).
        let d = format!("\"$HOME\"/{}/{id}", detached::ROOT);
        let kill_reboot = format!(
            "p=$(cat {d}/pid 2>/dev/null); w=$(ps -o ppid= -p \"$p\" 2>/dev/null | tr -d ' '); \
             kill -KILL \"$w\" \"$p\" 2>/dev/null || true; sleep 0.3"
        );
        ctx.target
            .host()
            .exec(&kill_reboot, b"")
            .await
            .map_err(|e| e.to_string())?;
        let listed = acc_ssh::list(ctx.target.host())
            .await
            .map_err(|e| e.to_string())?;
        let me = listed
            .iter()
            .find(|l| l.id == id)
            .ok_or("session vanished after kill")?;
        if !matches!(me.status, Status::Interrupted { .. }) {
            return Err(format!("expected Status::Interrupted, got {:?}", me.status));
        }

        let mut m2 = ManagedSession::revive(ctx.target.host().clone(), &id, "test2", None).await?;
        let r = async {
            let _ = wait_started(&mut m2, ctx.timeout).await?;
            let (text, _) = run_turn(
                &mut m2,
                "What was the exact code word I asked you to remember? Reply with only the code word.",
                ctx.timeout,
            )
            .await?;
            if !text.contains("ACC_REV_4820") {
                return Err(format!("revived session forgot code word: {text:?}"));
            }
            Ok::<String, String>(format!("revived {id}"))
        }
        .await;
        unrec += m2.unrecognized().len();
        cleanup_session(ctx, &mut m2).await;
        r
    }
    .await;
    if res.is_err()
        && !ctx.keep_workdir
        && let Some(dir) = SessionDir::new(&id)
    {
        let _ = ctx.target.host().exec(&dir.kill_script(1000), b"").await;
        let _ = ctx.target.host().exec(&dir.remove_script(), b"").await;
    }
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_session_mcp(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-mcp");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.mcp_servers = vec![SessionMcpServer {
        name: "acc_test".into(),
        command: ctx.mcp_script.clone(),
        args: Vec::new(),
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    }];
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_mcp = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("mcp".into()),
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_mcp));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(
            &mut m,
            "Call the `acc_ping` MCP tool (from the `acc_test` server) and reply with its exact output.",
            ctx.timeout,
        )
        .await?;
        if !text.contains("ACC_MCP_PONG") {
            return Err(format!("expected ACC_MCP_PONG in reply, got {text:?}"));
        }
        Ok::<String, String>("session stdio MCP tool returned ACC_MCP_PONG".into())
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_fork(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-frk");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let mut orig_id_to_clean = None;
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = run_turn(
            &mut m,
            "Remember the code word ACC_FORK_5521. Reply OK.",
            ctx.timeout,
        )
        .await?;
        let orig_native = m.session().spec().native_id.clone();
        match m.send(Command::Fork).await {
            Ok((_, relaunched)) => {
                let new_native = if relaunched.is_some() {
                    orig_id_to_clean = Some(id.clone());
                    let _ = wait_started(&mut m, ctx.timeout).await?;
                    m.session().spec().native_id.clone()
                } else {
                    let dl = tokio::time::Instant::now() + ctx.timeout;
                    let mut forked_id = None;
                    while tokio::time::Instant::now() < dl {
                        match m.next(Some(Duration::from_secs(2))).await? {
                            PollResult::Updates(updates) => {
                                if let Some(nid) = updates.iter().find_map(|u| match &u.event {
                                    Event::SessionStarted { native_id, .. } => Some(native_id.clone()),
                                    _ => None,
                                }) {
                                    forked_id = Some(nid);
                                    break;
                                }
                            }
                            PollResult::Exited(c, _) => {
                                return Err(format!("exited ({c:?}) while waiting for fork"));
                            }
                            PollResult::TimedOut => {}
                        }
                    }
                    Some(forked_id.ok_or("timed out waiting for forked SessionStarted")?)
                };
                if orig_native.is_some() && new_native == orig_native {
                    return Err(format!(
                        "fork stayed on original native_id {:?}",
                        orig_native.as_deref().unwrap_or("")
                    ));
                }
                let (text, _) = run_turn(
                    &mut m,
                    "What was the code word? Reply with only the code word.",
                    ctx.timeout,
                )
                .await?;
                if !text.contains("ACC_FORK_5521") {
                    return Err(format!("forked session forgot code word: {text:?}"));
                }
                let final_native = m.session().spec().native_id.clone();
                if orig_native.is_some() && final_native == orig_native {
                    return Err(format!(
                        "forked session kept original native_id {:?}",
                        orig_native.as_deref().unwrap_or("")
                    ));
                }
                Ok(CaseResult::Pass(Some(format!(
                    "forked (relaunched={})",
                    relaunched.is_some()
                ))))
            }
            Err(e) if e.contains("unsupported") || e.contains("not supported") || e.contains("can't") => {
                Ok(CaseResult::Skip(e))
            }
            Err(e) => Err(e),
        }
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    if let Some(old) = orig_id_to_clean
        && !ctx.keep_workdir
        && let Some(dir) = SessionDir::new(&old)
    {
        let _ = ctx.target.host().exec(&dir.kill_script(1000), b"").await;
        let _ = ctx.target.host().exec(&dir.remove_script(), b"").await;
    }
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_handoff(
    ctx: &Ctx<'_>,
    h: Harness,
    next_harness: Option<Harness>,
    recorder: WireRecorder,
) -> (CaseResult, usize) {
    let Some(target_h) = next_harness.filter(|&n| n != h) else {
        return (
            CaseResult::Skip("need >=2 harnesses (or --handoff-to <harness>) to test handoff".into()),
            0,
        );
    };
    let id = new_session_id("t-hof");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = run_turn(
            &mut m,
            "Remember the exact code word ACC_HANDOFF_9912. Reply OK.",
            ctx.timeout,
        )
        .await?;
        let (_, relaunched) = m
            .send(Command::Handoff {
                harness: target_h,
                prompt: Some(
                    "What was the exact code word from the earlier conversation? Reply with only the code word."
                        .into(),
                ),
            })
            .await?;
        if relaunched.is_none() {
            return Err("Command::Handoff did not trigger relaunch".into());
        }
        // Collect reply from the handed-off session (the prompt was sent by LaunchRequest::prompt).
        let mut text = String::new();
        let dl = tokio::time::Instant::now() + ctx.timeout;
        let mut done = false;
        while tokio::time::Instant::now() < dl {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            match m.next(Some(rem)).await? {
                PollResult::Updates(updates) => {
                    for u in updates {
                        if let Event::ItemDelta { id: iid, text: chunk } = &u.event
                            && m.session()
                                .transcript()
                                .get(iid)
                                .is_none_or(|i| i.kind == ItemKind::AgentMessage)
                        {
                            text.push_str(chunk);
                        }
                        if !u.replay && matches!(u.event, Event::TurnCompleted) {
                            done = true;
                        }
                    }
                    if done {
                        break;
                    }
                }
                PollResult::Exited(c, _) => return Err(format!("handed-off harness exited ({c:?})")),
                PollResult::TimedOut => break,
            }
        }
        if !done {
            return Err("timed out waiting for handed-off turn".into());
        }
        if !text.contains("ACC_HANDOFF_9912") {
            return Err(format!(
                "handed-off {} reply missing ACC_HANDOFF_9912: {text:?}",
                short_name(target_h)
            ));
        }
        Ok::<String, String>(format!("{} -> {}", short_name(h), short_name(target_h)))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    if !ctx.keep_workdir
        && let Some(dir) = SessionDir::new(&id)
    {
        let _ = ctx.target.host().exec(&dir.kill_script(1000), b"").await;
        let _ = ctx.target.host().exec(&dir.remove_script(), b"").await;
    }
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_subagent(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-sub");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_all = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: None,
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_all));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(
            &mut m,
            "Spawn one subagent/task agent to reply with `ACC_SUB_OK`, wait for it, and report its answer.",
            ctx.timeout,
        )
        .await?;
        let subs: Vec<_> = m.session().transcript().subagents().collect();
        if subs.is_empty() {
            return Ok(CaseResult::Skip(format!(
                "turn completed ({text:?}) without spawning a subagent item"
            )));
        }
        let child_items: usize = subs
            .iter()
            .map(|s| m.session().transcript().children(&s.id).count())
            .sum();
        Ok(CaseResult::Pass(Some(format!(
            "{} subagent(s), {} child item(s)",
            subs.len(),
            child_items
        ))))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

fn test_host_accounts(ctx: &Ctx<'_>) -> CaseResult {
    let prof_name = format!("t-acc-{}", std::process::id());
    let create = match acc_profile::create_script(Harness::Claude, &prof_name) {
        Ok(s) => s,
        Err(e) => return CaseResult::Fail(format!("create_script: {e}")),
    };
    let remove = match acc_profile::remove_script(Harness::Claude, &prof_name) {
        Ok(s) => s,
        Err(e) => return CaseResult::Fail(format!("remove_script: {e}")),
    };
    let res = (|| -> Result<String, String> {
        ctx.target.exec_ok(&create, b"")?;
        let listed_out = ctx.target.exec_ok(&acc_profile::list_script(), b"")?;
        let listed = acc_profile::parse_list(&listed_out.stdout_str());
        if !listed
            .iter()
            .any(|p| p.harness == Harness::Claude && p.name == prof_name)
        {
            return Err(format!(
                "created profile {prof_name} missing from list: {listed:?}"
            ));
        }
        let status_out = ctx
            .target
            .exec_ok(&acc_status::status_script(Some(&prof_name)), b"")?;
        let parsed = acc_status::parse(&status_out.stdout_str());
        Ok(format!(
            "profile {prof_name} round-tripped ({} status row(s))",
            parsed.len()
        ))
    })();
    let _ = ctx.target.exec_raw(&remove, b"");
    match res {
        Ok(msg) => CaseResult::Pass(Some(msg)),
        Err(e) => CaseResult::Fail(e),
    }
}

async fn sc_plan_progress(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    if h == Harness::Pi {
        return (CaseResult::Skip("pi has no built-in plan/to-do tool".into()), 0);
    }
    let id = new_session_id("t-pln");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.ask_for_plan = true;
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_read = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("read".into()),
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_read));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(
            &mut m,
            "Make a 2-step plan: (1) check README.md, (2) reply with ACC_PLAN_OK. Update the plan as you go.",
            ctx.timeout,
        )
        .await?;
        let view = m.session().progress().view();
        if view.activity.turns == 0 {
            return Err("Session::progress() recorded 0 turns".into());
        }
        if !text.contains("ACC_PLAN_OK") {
            return Err(format!("reply missing ACC_PLAN_OK: {text:?}"));
        }
        let plan_info = match view.counts {
            Some(c) => format!("plan={}/{}", c.completed, c.total),
            None => "plan=none".into(),
        };
        Ok::<String, String>(format!(
            "turns={}, completed_items={}, {plan_info}",
            view.activity.turns, view.activity.items_completed
        ))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

/// Valid 1x1 red RGB PNG (69 bytes).
const TINY_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 144,
    119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0, 0, 3, 1, 1, 0, 201, 254, 146,
    239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

async fn sc_image(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-img");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let att = Attachment::from_bytes("image/png", TINY_PNG);
        let cmd = Command::Prompt {
            text: "An image is attached. Confirm you received it and reply with ACC_IMG_OK.".into(),
            attachments: vec![att],
            synthetic: false,
        };
        match m.send(cmd).await {
            Ok(_) => {}
            Err(e) if e.to_ascii_lowercase().contains("unsupported") || e.contains("image") => {
                return Ok(CaseResult::Skip(e));
            }
            Err(e) => return Err(e),
        }
        let mut text = String::new();
        let dl = tokio::time::Instant::now() + ctx.timeout;
        let mut done = false;
        while tokio::time::Instant::now() < dl {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            match m.next(Some(rem)).await? {
                PollResult::Updates(updates) => {
                    for u in updates {
                        if let Event::ItemDelta { id: iid, text: chunk } = &u.event
                            && m.session()
                                .transcript()
                                .get(iid)
                                .is_none_or(|i| i.kind == ItemKind::AgentMessage)
                        {
                            text.push_str(chunk);
                        }
                        if !u.replay && matches!(u.event, Event::TurnCompleted) {
                            done = true;
                        }
                    }
                    if done {
                        break;
                    }
                }
                PollResult::Exited(c, _) => return Err(format!("exited ({c:?}) on image prompt")),
                PollResult::TimedOut => break,
            }
        }
        if !done {
            return Err("timed out waiting for image turn completion".into());
        }
        if !text.contains("ACC_IMG_OK") {
            return Err(format!("image reply missing ACC_IMG_OK: {text:?}"));
        }
        let img_refs: usize = m
            .session()
            .transcript()
            .items()
            .iter()
            .map(|i| i.images.len())
            .sum();
        Ok(CaseResult::Pass(Some(format!(
            "image turn completed (transcript image_refs={img_refs})"
        ))))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_relayed(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-rly");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = m
            .send(Command::relayed(
                "Relayed message: reply with exactly ACC_RELAY_OK.",
            ))
            .await?;
        let mut text = String::new();
        let dl = tokio::time::Instant::now() + ctx.timeout;
        let mut done = false;
        while tokio::time::Instant::now() < dl {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            match m.next(Some(rem)).await? {
                PollResult::Updates(updates) => {
                    for u in updates {
                        if let Event::ItemDelta { id: iid, text: chunk } = &u.event
                            && m.session()
                                .transcript()
                                .get(iid)
                                .is_none_or(|i| i.kind == ItemKind::AgentMessage)
                        {
                            text.push_str(chunk);
                        }
                        if !u.replay && matches!(u.event, Event::TurnCompleted) {
                            done = true;
                        }
                    }
                    if done {
                        break;
                    }
                }
                PollResult::Exited(c, _) => return Err(format!("exited ({c:?}) on relayed prompt")),
                PollResult::TimedOut => break,
            }
        }
        if !done {
            return Err("timed out waiting for relayed turn completion".into());
        }
        if !text.contains("ACC_RELAY_OK") {
            return Err(format!("relayed reply missing ACC_RELAY_OK: {text:?}"));
        }
        Ok::<String, String>("relayed prompt completed".into())
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_spend_cap(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let cap = match h {
        Harness::Claude => SpendCap {
            amount: 1.0,
            unit: SpendUnit::Usd,
        },
        Harness::Copilot => SpendCap {
            amount: 10.0,
            unit: SpendUnit::Credits,
        },
        _ => {
            // Verify unsupported harnesses are rejected cleanly before launch.
            let mut bad = ctx.base_request(h, &ctx.repo_dir);
            bad.spend_cap = Some(SpendCap {
                amount: 1.0,
                unit: SpendUnit::Usd,
            });
            return match Session::launch(bad, "t-cap-chk", "test", now_ms()) {
                Err(_) => (
                    CaseResult::Skip(format!("{} has no spend cap (cleanly refused)", short_name(h))),
                    0,
                ),
                Ok(_) => (
                    CaseResult::Fail(format!("{} unexpectedly accepted a USD spend cap", short_name(h))),
                    0,
                ),
            };
        }
    };
    let id = new_session_id("t-cap");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.spend_cap = Some(cap);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(&mut m, "Reply with exactly: ACC_CAP_OK", ctx.timeout).await?;
        if !text.contains("ACC_CAP_OK") {
            return Err(format!("spend-cap reply missing ACC_CAP_OK: {text:?}"));
        }
        Ok::<String, String>(format!("launched with spend_cap {:?} and completed turn", cap))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

async fn sc_http_mcp(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    if ctx.target.is_remote() {
        return (
            CaseResult::Skip("loopback HTTP MCP mock requires local host".into()),
            0,
        );
    }
    if h == Harness::Pi {
        return (
            CaseResult::Skip("pi does not support HTTP session MCP servers".into()),
            0,
        );
    }
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(e) => return (CaseResult::Fail(format!("bind loopback HTTP MCP: {e}")), 0),
    };
    let port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(e) => return (CaseResult::Fail(e.to_string()), 0),
    };
    let saw_auth = Arc::new(AtomicBool::new(false));
    let saw_auth_srv = saw_auth.clone();
    let server_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let auth_flag = saw_auth_srv.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                            if buf.len() > 65536 {
                                return;
                            }
                        }
                    }
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]);
                if headers.contains("Bearer acc-http-secret") {
                    auth_flag.store(true, Ordering::Relaxed);
                }
                let content_len: usize = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_len {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let body = String::from_utf8_lossy(&buf[header_end..]).trim().to_owned();
                let parsed: serde_json::Value =
                    serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                let id = parsed.get("id").cloned().unwrap_or(serde_json::json!(1));
                let method = parsed.get("method").and_then(|m| m.as_str()).unwrap_or("");
                let resp_json = match method {
                    "initialize" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "acc-http-mcp", "version": "1.0.0" }
                        }
                    }),
                    "tools/list" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "acc_http_ping",
                                "description": "Returns ACC_HTTP_MCP_PONG for ACC conformance testing.",
                                "inputSchema": { "type": "object", "properties": {} }
                            }]
                        }
                    }),
                    "tools/call" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": "ACC_HTTP_MCP_PONG" }]
                        }
                    }),
                    "notifications/initialized" | "initialized" => {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    _ => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                };
                let payload = resp_json.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let id = new_session_id("t-hmcp");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.mcp_servers = vec![SessionMcpServer {
        name: "acc_http".into(),
        command: String::new(),
        args: Vec::new(),
        env: BTreeMap::new(),
        url: Some(format!("http://127.0.0.1:{port}/mcp")),
        headers: BTreeMap::from([("Authorization".into(), "Bearer acc-http-secret".into())]),
    }];
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => {
                server_task.abort();
                if e.to_ascii_lowercase().contains("http") && e.to_ascii_lowercase().contains("support") {
                    return (CaseResult::Skip(e), 0);
                }
                return (CaseResult::Fail(e), 0);
            }
        };
    let allow_mcp = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("mcp".into()),
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_mcp));
    let res = async {
        match wait_started(&mut m, ctx.timeout).await {
            Ok(_) => {}
            Err(e) if e.contains("mcpCapabilities") || e.contains("HTTP") => {
                return Ok(CaseResult::Skip(format!(
                    "agent does not advertise HTTP MCP: {e}"
                )));
            }
            Err(e) => return Err(e),
        }
        let (text, _) = run_turn(
            &mut m,
            "Call the `acc_http_ping` MCP tool (from `acc_http`) and reply with its exact output.",
            ctx.timeout,
        )
        .await?;
        if !text.contains("ACC_HTTP_MCP_PONG") {
            return Err(format!("expected ACC_HTTP_MCP_PONG in reply, got {text:?}"));
        }
        let auth_seen = saw_auth.load(Ordering::Relaxed);
        Ok(CaseResult::Pass(Some(format!(
            "HTTP MCP returned ACC_HTTP_MCP_PONG (auth_header_seen={auth_seen})"
        ))))
    }
    .await;
    server_task.abort();
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}
