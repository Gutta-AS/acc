//! `acc race`: run multiple `(harness, model)` entries concurrently on the
//! same task in isolated git worktrees, run an optional per-worktree verifier,
//! capture diffs + full wire recordings into a portable Run Bundle (`race.json`),
//! retry failed entries, and merge/pick a winner cleanly.
//!
//! Pure CLI-layer orchestration built directly on `ManagedSession`,
//! `WireRecorder`, `acc_core::worktree`, `acc_core::sandbox`, and
//! `acc_core::policy`. Zero additions to `acc-core`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use acc_core::command::OptionId;
use acc_core::event::{ItemKind, Usage};
use acc_core::harness::Launcher;
use acc_core::item::parse_unified;
use acc_core::policy::Policy;
use acc_core::sandbox::{Preset, Sandbox};
use acc_core::session::{LaunchRequest, SpendCap, SpendUnit};
use acc_core::state::{BlockKind, RunState};
use acc_core::Event;
use acc_ssh::Host;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::LocalSet;

use crate::host::{
    HostArgs, Target, new_session_id, now_ms, parse_harness, parse_kv, read_image_attachment,
    short_name,
};
use crate::session_rt::{ManagedSession, PollResult, WireRecorder};

const RACE_SCHEMA_VERSION: u32 = 1;
const SLOT_LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";

#[derive(Debug, Clone, Args)]
pub struct RaceArgs {
    #[command(subcommand)]
    pub command: RaceCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum RaceCmd {
    /// Run multiple (harness, model) entries concurrently on the same task.
    Run(Box<RaceRunArgs>),
    /// Re-run only failed/timed-out entries of an existing race bundle in place.
    Retry(RaceRetryArgs),
    /// Show status summary (table or --json) for a race bundle.
    Status(RaceStatusArgs),
    /// Reveal harness, model, cost and latency identities on a blind race bundle.
    Reveal(RaceRevealArgs),
    /// Pick a winning candidate (by blind slot A..Z, 1..N, or id), optionally merging its worktree.
    Pick(RacePickArgs),
    /// Discard all remaining worktrees created by a race bundle.
    Discard(RaceDiscardArgs),
}

#[derive(Debug, Clone, Args)]
pub struct RaceRunArgs {
    /// Target repository / working directory on the host.
    #[arg(default_value = ".")]
    pub cwd: String,

    /// Competitor spec (`harness`, `harness:model`, or `id=harness:model`; repeatable).
    #[arg(short = 'e', long = "entry", value_name = "SPEC")]
    pub entries: Vec<String>,
    /// Roster JSON file (array of entries, or object with `entries` / `competitors`).
    #[arg(long, value_name = "PATH")]
    pub roster: Option<String>,
    /// Restrict roster entries to a comma-separated list of ids.
    #[arg(long, value_name = "IDS")]
    pub only: Option<String>,

    /// Prompt text sent to every entry.
    #[arg(long, value_name = "TEXT")]
    pub prompt: Option<String>,
    /// Read prompt text from a file.
    #[arg(long, value_name = "PATH")]
    pub prompt_file: Option<String>,
    /// Image file(s) attached to the prompt (repeatable).
    #[arg(long = "attach-image", value_name = "PATH")]
    pub attach_image: Vec<String>,
    /// Append instructions to each harness's system prompt.
    #[arg(long, value_name = "TEXT")]
    pub system_prompt: Option<String>,
    /// Read appended system prompt instructions from a file.
    #[arg(long, value_name = "PATH")]
    pub system_prompt_file: Option<String>,
    /// Ask agents to maintain a to-do list.
    #[arg(long)]
    pub ask_for_plan: bool,

    /// Output directory for the portable Run Bundle (`race.json`, diffs, recordings).
    #[arg(short = 'o', long, value_name = "DIR")]
    pub out: Option<String>,
    /// Optional race label / slug used in default output path and worktree names.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Default permission / yolo mode for entries that do not set their own.
    #[arg(long, value_name = "MODE")]
    pub permission: Option<String>,
    /// Live permission `Policy` JSON.
    #[arg(long, value_name = "JSON")]
    pub policy: Option<String>,
    /// Read live permission `Policy` JSON from a file.
    #[arg(long, value_name = "PATH")]
    pub policy_file: Option<String>,
    /// Spend cap per candidate as `AMOUNT:usd` or `AMOUNT:credits` (Claude / Copilot).
    #[arg(long, value_name = "AMOUNT:UNIT")]
    pub spend_cap: Option<String>,

    /// Base commit/ref for each candidate's isolated git worktree.
    #[arg(long, value_name = "REF")]
    pub worktree_base: Option<String>,
    /// Fetch remote before creating worktrees.
    #[arg(long)]
    pub worktree_fetch: bool,
    /// Run directly in CWD without creating git worktrees (only safe for read-only tasks or --concurrency 1).
    #[arg(long)]
    pub no_worktree: bool,

    /// Confine each harness with Seatbelt (macOS) or bubblewrap (Linux).
    #[arg(long, num_args = 0..=1, default_missing_value = "workspace", value_name = "PRESET")]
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

    /// Optional POSIX shell command executed inside each candidate's worktree after its turn completes.
    #[arg(long, value_name = "CMD")]
    pub verify: Option<String>,
    /// Timeout in seconds for `--verify` per candidate [default: 120].
    #[arg(long, default_value_t = 120, value_name = "SECS")]
    pub verify_timeout: u64,

    /// Maximum number of concurrent candidates [default: 4].
    #[arg(short = 'j', long, default_value_t = 4, value_name = "N")]
    pub concurrency: usize,
    /// Per-candidate agent runtime timeout in seconds [default: 300].
    #[arg(long, default_value_t = 300, value_name = "SECS")]
    pub timeout: u64,
    /// Randomize blind slot labels (A..Z) and hide harness/model/cost until `acc race reveal` or `pick`.
    #[arg(long)]
    pub blind: bool,
    /// Keep host detached session directories under ~/.acc/s/<id> after recording into the bundle.
    #[arg(long)]
    pub keep_sessions: bool,
    /// Extra metadata label `KEY=VALUE` recorded on every session (repeatable).
    #[arg(long = "label", value_name = "KEY=VAL")]
    pub labels: Vec<String>,
    /// Print final manifest JSON to stdout (blind-redacted when `--blind` is set).
    #[arg(long)]
    pub json: bool,

    #[command(flatten)]
    pub host: HostArgs,
}

#[derive(Debug, Clone, Args)]
pub struct RaceRetryArgs {
    /// Path to an existing race bundle directory containing `race.json`.
    pub dir: String,
    /// Also retry candidates whose agent completed but `--verify` failed.
    #[arg(long)]
    pub include_verify_failed: bool,
    /// Override concurrency for the retry batch.
    #[arg(short = 'j', long, value_name = "N")]
    pub concurrency: Option<usize>,
    /// Override per-candidate timeout in seconds.
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<u64>,
    /// Print updated manifest JSON to stdout.
    #[arg(long)]
    pub json: bool,

    #[command(flatten)]
    pub host: HostArgs,
}

#[derive(Debug, Clone, Args)]
pub struct RaceStatusArgs {
    /// Path to a race bundle directory containing `race.json`.
    pub dir: String,
    /// Print JSON instead of a formatted table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct RaceRevealArgs {
    /// Path to a race bundle directory containing `race.json`.
    pub dir: String,
    /// Print full revealed manifest JSON to stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct RacePickArgs {
    /// Path to a race bundle directory containing `race.json`.
    pub dir: String,
    /// Candidate selector: blind slot letter (`A`), 1-based slot number (`1`), `Candidate A`, or entry id.
    pub candidate: String,
    /// Commit and merge the picked worktree into the repository's branch.
    #[arg(long)]
    pub merge: bool,
    /// Squash the picked worktree into a single commit on the target branch (implies `--merge`).
    #[arg(long)]
    pub squash: bool,
    /// Commit message when merging/squashing.
    #[arg(short = 'm', long, value_name = "MESSAGE")]
    pub message: Option<String>,
    /// Discard all other candidates' worktrees after picking.
    #[arg(long)]
    pub discard_others: bool,
    /// Print updated manifest JSON to stdout.
    #[arg(long)]
    pub json: bool,

    #[command(flatten)]
    pub host: HostArgs,
}

#[derive(Debug, Clone, Args)]
pub struct RaceDiscardArgs {
    /// Path to a race bundle directory containing `race.json`.
    pub dir: String,

    #[command(flatten)]
    pub host: HostArgs,
}

/// One competitor entry loaded from `--entry` or `--roster`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RosterEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    pub harness: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub permission: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub launcher_args: Vec<String>,
    #[serde(default)]
    pub program: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    Queued,
    Running,
    Done,
    Failed,
    TimedOut,
    AuthRequired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyResult {
    pub exit_code: Option<i32>,
    pub passed: bool,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout_path: String,
    pub stderr_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaceCandidate {
    pub id: String,
    pub label: String,
    pub blind_slot: usize,
    pub blind_label: String,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launcher_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,

    pub status: CandidateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub wall_clock_ms: u64,
    pub turns: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    pub diff_files: usize,
    pub diff_added: usize,
    pub diff_removed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifyResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub record_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PickedRecord {
    pub candidate_id: String,
    pub blind_label: String,
    pub merged: bool,
    pub squash: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub picked_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaceManifest {
    pub schema_version: u32,
    pub race_id: String,
    pub created_at_ms: u64,
    pub cwd: String,
    pub host_dest: String,
    pub blind: bool,
    pub revealed: bool,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attach_images: Vec<String>,
    #[serde(default)]
    pub ask_for_plan: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_cmd: Option<String>,
    pub verify_timeout_sec: u64,
    pub timeout_sec: u64,
    pub concurrency: usize,
    pub use_worktree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_base: Option<String>,
    #[serde(default)]
    pub worktree_fetch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
    #[serde(default)]
    pub require_sandbox: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<Policy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_cap: Option<SpendCap>,
    #[serde(default)]
    pub keep_sessions: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    pub candidates: Vec<RaceCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked: Option<PickedRecord>,
}

pub fn run(args: RaceArgs) -> Result<ExitCode, String> {
    match args.command {
        RaceCmd::Run(a) => cmd_run(*a),
        RaceCmd::Retry(a) => cmd_retry(a),
        RaceCmd::Status(a) => cmd_status(a),
        RaceCmd::Reveal(a) => cmd_reveal(a),
        RaceCmd::Pick(a) => cmd_pick(a),
        RaceCmd::Discard(a) => cmd_discard(a),
    }
}

fn cmd_run(args: RaceRunArgs) -> Result<ExitCode, String> {
    let prompt = match (&args.prompt, &args.prompt_file) {
        (Some(_), Some(_)) => return Err("pass either --prompt or --prompt-file, not both".into()),
        (Some(p), None) => p.clone(),
        (None, Some(path)) => {
            fs::read_to_string(path).map_err(|e| format!("read prompt {path}: {e}"))?
        }
        (None, None) => return Err("missing --prompt <TEXT> or --prompt-file <PATH>".into()),
    };
    if prompt.trim().is_empty() {
        return Err("prompt is empty".into());
    }

    let system_prompt = match (&args.system_prompt, &args.system_prompt_file) {
        (Some(_), Some(_)) => {
            return Err("pass either --system-prompt or --system-prompt-file, not both".into());
        }
        (Some(s), None) => Some(s.clone()),
        (None, Some(path)) => {
            Some(fs::read_to_string(path).map_err(|e| format!("read system prompt {path}: {e}"))?)
        }
        (None, None) => None,
    };

    let entries = load_entries(
        &args.entries,
        args.roster.as_deref(),
        args.only.as_deref(),
        args.permission.as_deref(),
    )?;
    if entries.is_empty() {
        return Err("no entries selected (pass --entry <harness[:model]> or --roster <file>)".into());
    }

    let policy = load_policy(args.policy.as_deref(), args.policy_file.as_deref())?;
    let sandbox = build_sandbox(
        args.sandbox.as_deref(),
        &args.sandbox_write,
        &args.sandbox_hide,
        args.sandbox_show_credentials,
        args.require_sandbox,
    )?;
    let spend_cap = match &args.spend_cap {
        Some(raw) => Some(parse_spend_cap(raw)?),
        None => None,
    };
    let mut labels = BTreeMap::new();
    for kv in &args.labels {
        let (k, v) = parse_kv(kv)?;
        labels.insert(k, v);
    }

    // Validate image attachments up front before launching anything.
    for img in &args.attach_image {
        let _ = read_image_attachment(img)?;
    }

    let target = Target::connect(&args.host)?;
    let cwd = target.resolve_cwd(&args.cwd)?;

    let race_id = make_race_id(args.name.as_deref());
    let out_dir = match &args.out {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(".acc-race").join(&race_id),
    };
    fs::create_dir_all(out_dir.join("candidates"))
        .map_err(|e| format!("create output dir {}: {e}", out_dir.display()))?;
    fs::write(out_dir.join("prompt.txt"), &prompt)
        .map_err(|e| format!("write prompt.txt: {e}"))?;

    let slots = if args.blind {
        shuffled_slots(entries.len())
    } else {
        (0..entries.len()).collect()
    };

    let candidates: Vec<RaceCandidate> = entries
        .into_iter()
        .enumerate()
        .map(|(i, e)| {
            let slot = slots[i];
            let blind_label = slot_label(slot);
            let record_dir = out_dir
                .join("candidates")
                .join(&e.id)
                .join("acc")
                .to_string_lossy()
                .into_owned();
            RaceCandidate {
                id: e.id.clone(),
                label: e.label.unwrap_or_else(|| e.id.clone()),
                blind_slot: slot,
                blind_label,
                harness: e.harness,
                requested_model: e.model,
                resolved_model: None,
                permission: e.permission,
                agent: e.agent,
                account: e.account,
                launcher_args: e.launcher_args,
                program: e.program,
                status: CandidateStatus::Queued,
                session_id: None,
                worktree: None,
                worktree_dir: None,
                branch: None,
                wall_clock_ms: 0,
                turns: 0,
                usage: None,
                diff_files: 0,
                diff_added: 0,
                diff_removed: 0,
                diff_path: None,
                verify: None,
                error: None,
                record_dir,
            }
        })
        .collect();

    let manifest = RaceManifest {
        schema_version: RACE_SCHEMA_VERSION,
        race_id: race_id.clone(),
        created_at_ms: now_ms(),
        cwd,
        host_dest: args.host.display_dest(),
        blind: args.blind,
        revealed: !args.blind,
        prompt,
        system_prompt,
        attach_images: args.attach_image,
        ask_for_plan: args.ask_for_plan,
        verify_cmd: args.verify,
        verify_timeout_sec: args.verify_timeout,
        timeout_sec: args.timeout,
        concurrency: args.concurrency.max(1),
        use_worktree: !args.no_worktree,
        worktree_base: args.worktree_base,
        worktree_fetch: args.worktree_fetch,
        sandbox,
        require_sandbox: args.require_sandbox,
        policy,
        spend_cap,
        keep_sessions: args.keep_sessions,
        labels,
        candidates,
        picked: None,
    };

    write_manifest(&out_dir, &manifest)?;
    let indices: Vec<usize> = (0..manifest.candidates.len()).collect();
    if !args.json {
        eprintln!(
            "acc race: {} ({} candidates, concurrency {}, out {})",
            manifest.race_id,
            manifest.candidates.len(),
            manifest.concurrency,
            out_dir.display()
        );
    }

    let final_manifest = execute_batch(&target, &out_dir, manifest, indices, !args.json)?;
    output_manifest(&final_manifest, &out_dir, args.json)?;

    let any_ok = final_manifest
        .candidates
        .iter()
        .any(|c| c.status == CandidateStatus::Done && c.verify.as_ref().is_none_or(|v| v.passed));
    Ok(if any_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn cmd_retry(args: RaceRetryArgs) -> Result<ExitCode, String> {
    let out_dir = PathBuf::from(&args.dir);
    let mut manifest = read_manifest(&out_dir)?;
    if manifest.picked.is_some() {
        return Err("cannot retry a race that already has a picked winner".into());
    }
    if let Some(c) = args.concurrency {
        manifest.concurrency = c.max(1);
    }
    if let Some(t) = args.timeout {
        manifest.timeout_sec = t;
    }

    let indices: Vec<usize> = manifest
        .candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            c.status != CandidateStatus::Done
                || (args.include_verify_failed
                    && c.verify.as_ref().is_some_and(|v| !v.passed))
        })
        .map(|(i, _)| i)
        .collect();

    if indices.is_empty() {
        if !args.json {
            eprintln!("acc race: no failed candidates to retry in {}", out_dir.display());
        }
        output_manifest(&manifest, &out_dir, args.json)?;
        return Ok(ExitCode::SUCCESS);
    }

    for &i in &indices {
        let c = &mut manifest.candidates[i];
        c.status = CandidateStatus::Queued;
        c.error = None;
        c.verify = None;
        c.wall_clock_ms = 0;
        c.turns = 0;
        c.usage = None;
    }
    write_manifest(&out_dir, &manifest)?;

    let target = Target::connect(&args.host)?;
    if !args.json {
        eprintln!(
            "acc race: retrying {} failed candidate(s) in {}",
            indices.len(),
            out_dir.display()
        );
    }
    let final_manifest = execute_batch(&target, &out_dir, manifest, indices, !args.json)?;
    output_manifest(&final_manifest, &out_dir, args.json)?;
    Ok(ExitCode::SUCCESS)
}

fn cmd_status(args: RaceStatusArgs) -> Result<ExitCode, String> {
    let out_dir = PathBuf::from(&args.dir);
    let manifest = read_manifest(&out_dir)?;
    output_manifest(&manifest, &out_dir, args.json)?;
    Ok(ExitCode::SUCCESS)
}

fn cmd_reveal(args: RaceRevealArgs) -> Result<ExitCode, String> {
    let out_dir = PathBuf::from(&args.dir);
    let mut manifest = read_manifest(&out_dir)?;
    manifest.revealed = true;
    write_manifest(&out_dir, &manifest)?;
    output_manifest(&manifest, &out_dir, args.json)?;
    Ok(ExitCode::SUCCESS)
}

fn cmd_pick(args: RacePickArgs) -> Result<ExitCode, String> {
    let out_dir = PathBuf::from(&args.dir);
    let mut manifest = read_manifest(&out_dir)?;
    let idx = resolve_candidate_selector(&manifest, &args.candidate)?;
    let cand_id = manifest.candidates[idx].id.clone();
    let blind_label = manifest.candidates[idx].blind_label.clone();
    let winner_wt = manifest.candidates[idx].worktree.clone();
    let do_merge = args.merge || args.squash;

    if do_merge || args.discard_others {
        let target = Target::connect(&args.host)?;
        if do_merge {
            let wt = winner_wt
                .as_deref()
                .ok_or_else(|| format!("candidate {cand_id:?} has no git worktree to merge"))?;
            let msg = args
                .message
                .clone()
                .unwrap_or_else(|| format!("acc race pick: {cand_id} ({})", manifest.race_id));
            let script = acc_core::worktree::merge_script(wt, &msg, args.squash);
            target.exec_ok(&script, b"")?;
            if !args.json {
                eprintln!(
                    "acc race: merged worktree {wt} ({})",
                    if args.squash { "squashed" } else { "merged" }
                );
            }
        }
        if args.discard_others {
            for (i, c) in manifest.candidates.iter().enumerate() {
                if i == idx {
                    continue;
                }
                if let Some(wt) = c.worktree.as_deref() {
                    let script = acc_core::worktree::discard_script(wt);
                    let _ = target.exec_raw(&script, b"");
                }
            }
            if !args.json {
                eprintln!("acc race: discarded non-winning worktrees");
            }
        }
    }

    manifest.revealed = true;
    manifest.picked = Some(PickedRecord {
        candidate_id: cand_id,
        blind_label,
        merged: do_merge,
        squash: args.squash,
        message: args.message,
        picked_at_ms: now_ms(),
    });
    write_manifest(&out_dir, &manifest)?;
    output_manifest(&manifest, &out_dir, args.json)?;
    Ok(ExitCode::SUCCESS)
}

fn cmd_discard(args: RaceDiscardArgs) -> Result<ExitCode, String> {
    let out_dir = PathBuf::from(&args.dir);
    let manifest = read_manifest(&out_dir)?;
    let target = Target::connect(&args.host)?;
    let mut removed = 0usize;
    for c in &manifest.candidates {
        if let Some(wt) = c.worktree.as_deref() {
            let script = acc_core::worktree::discard_script(wt);
            if let Ok(out) = target.exec_raw(&script, b"")
                && out.code == Some(0)
            {
                removed += 1;
            }
        }
    }
    eprintln!("acc race: discarded {removed} worktree(s) for {}", manifest.race_id);
    Ok(ExitCode::SUCCESS)
}

fn execute_batch(
    target: &Target,
    out_dir: &Path,
    manifest: RaceManifest,
    indices: Vec<usize>,
    print_progress: bool,
) -> Result<RaceManifest, String> {
    let host = target.host().clone();
    let shared = Arc::new(Mutex::new(manifest));
    let out_dir = Arc::new(out_dir.to_path_buf());

    let concurrency = target.block_on(async { shared.lock().await.concurrency.max(1) });
    let sem = Arc::new(Semaphore::new(concurrency));

    target.block_on(async {
        let local = LocalSet::new();
        local
            .run_until(async {
                let mut handles = Vec::with_capacity(indices.len());
                for idx in indices {
                    let host = host.clone();
                    let shared = shared.clone();
                    let out_dir = out_dir.clone();
                    let sem = sem.clone();
                    handles.push(tokio::task::spawn_local(async move {
                        let Ok(_permit) = sem.acquire_owned().await else {
                            return;
                        };
                        run_one_candidate(host, shared, out_dir, idx, print_progress).await;
                    }));
                }
                for h in handles {
                    if let Err(e) = h.await {
                        eprintln!("acc race: worker panicked: {e}");
                    }
                }
            })
            .await;
    });

    let final_manifest = target.block_on(async { shared.lock().await.clone() });
    write_manifest(out_dir.as_ref(), &final_manifest)?;
    Ok(final_manifest)
}

async fn run_one_candidate(
    host: Arc<Host>,
    shared: Arc<Mutex<RaceManifest>>,
    out_dir: Arc<PathBuf>,
    idx: usize,
    print_progress: bool,
) {
    let (
        race_id,
        base_cwd,
        prompt,
        system_prompt,
        attach_images,
        ask_for_plan,
        verify_cmd,
        verify_timeout_sec,
        timeout_sec,
        use_worktree,
        worktree_base,
        worktree_fetch,
        sandbox,
        require_sandbox,
        policy,
        spend_cap,
        keep_sessions,
        labels,
        blind,
        cand_snapshot,
    ) = {
        let mut m = shared.lock().await;
        m.candidates[idx].status = CandidateStatus::Running;
        let _ = write_manifest(out_dir.as_ref(), &m);
        (
            m.race_id.clone(),
            m.cwd.clone(),
            m.prompt.clone(),
            m.system_prompt.clone(),
            m.attach_images.clone(),
            m.ask_for_plan,
            m.verify_cmd.clone(),
            m.verify_timeout_sec,
            m.timeout_sec,
            m.use_worktree,
            m.worktree_base.clone(),
            m.worktree_fetch,
            m.sandbox.clone(),
            m.require_sandbox,
            m.policy.clone(),
            m.spend_cap,
            m.keep_sessions,
            m.labels.clone(),
            m.blind,
            m.candidates[idx].clone(),
        )
    };

    let display_name = if blind {
        cand_snapshot.blind_label.clone()
    } else {
        format!(
            "{} ({}{})",
            cand_snapshot.id,
            cand_snapshot.harness,
            cand_snapshot
                .requested_model
                .as_deref()
                .map(|m| format!(":{m}"))
                .unwrap_or_default()
        )
    };
    if print_progress {
        eprintln!("  [{display_name}] starting...");
    }

    let start = Instant::now();
    let outcome = execute_candidate_inner(
        &host,
        &out_dir,
        &race_id,
        &base_cwd,
        &prompt,
        system_prompt,
        &attach_images,
        ask_for_plan,
        verify_cmd.as_deref(),
        verify_timeout_sec,
        timeout_sec,
        use_worktree,
        worktree_base.as_deref(),
        worktree_fetch,
        sandbox,
        require_sandbox,
        policy,
        spend_cap,
        keep_sessions,
        labels,
        &cand_snapshot,
    )
    .await;

    let wall_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut m = shared.lock().await;
    let c = &mut m.candidates[idx];
    c.wall_clock_ms = wall_ms;
    match outcome {
        Ok(res) => {
            c.status = res.status;
            c.session_id = Some(res.session_id);
            c.worktree = res.worktree;
            c.worktree_dir = res.worktree_dir;
            c.branch = res.branch;
            c.resolved_model = res.resolved_model;
            c.turns = res.turns;
            c.usage = res.usage;
            c.diff_files = res.diff_files;
            c.diff_added = res.diff_added;
            c.diff_removed = res.diff_removed;
            c.diff_path = res.diff_path;
            c.verify = res.verify;
            c.error = res.error;
        }
        Err(err) => {
            c.status = CandidateStatus::Failed;
            c.error = Some(err);
        }
    }
    if print_progress {
        let summary = match c.status {
            CandidateStatus::Done => {
                let v = match &c.verify {
                    Some(vr) if vr.passed => " verify=PASS",
                    Some(_) => " verify=FAIL",
                    None => "",
                };
                format!(
                    "done ({:.1}s, {} file(s) +{}/-{}{v})",
                    wall_ms as f64 / 1000.0,
                    c.diff_files,
                    c.diff_added,
                    c.diff_removed
                )
            }
            CandidateStatus::TimedOut => format!("timed out after {timeout_sec}s"),
            CandidateStatus::AuthRequired => {
                if blind {
                    "auth required (reveal for details)".to_owned()
                } else {
                    format!(
                        "auth required: {}",
                        c.error.as_deref().unwrap_or("sign in required")
                    )
                }
            }
            _ => {
                if blind {
                    "failed (reveal for details)".to_owned()
                } else {
                    format!("failed: {}", c.error.as_deref().unwrap_or("unknown error"))
                }
            }
        };
        eprintln!("  [{display_name}] {summary}");
    }
    let _ = write_manifest(out_dir.as_ref(), &m);
}

struct CandidateOutcome {
    status: CandidateStatus,
    session_id: String,
    worktree: Option<String>,
    worktree_dir: Option<String>,
    branch: Option<String>,
    resolved_model: Option<String>,
    turns: usize,
    usage: Option<Usage>,
    diff_files: usize,
    diff_added: usize,
    diff_removed: usize,
    diff_path: Option<String>,
    verify: Option<VerifyResult>,
    error: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn execute_candidate_inner(
    host: &Arc<Host>,
    out_dir: &Path,
    race_id: &str,
    base_cwd: &str,
    prompt: &str,
    system_prompt: Option<String>,
    attach_images: &[String],
    ask_for_plan: bool,
    verify_cmd: Option<&str>,
    verify_timeout_sec: u64,
    timeout_sec: u64,
    use_worktree: bool,
    worktree_base: Option<&str>,
    worktree_fetch: bool,
    sandbox: Option<Sandbox>,
    require_sandbox: bool,
    policy: Option<Policy>,
    spend_cap: Option<SpendCap>,
    keep_sessions: bool,
    mut labels: BTreeMap<String, String>,
    cand: &RaceCandidate,
) -> Result<CandidateOutcome, String> {
    let harness = parse_harness(&cand.harness)?;
    let session_id = new_session_id("r");
    let cand_dir = out_dir.join("candidates").join(&cand.id);
    let rec_dir = cand_dir.join("acc");
    fs::create_dir_all(&rec_dir).map_err(|e| format!("create {}: {e}", rec_dir.display()))?;

    let mut run_cwd = base_cwd.to_owned();
    let mut worktree = None;
    let mut worktree_dir = None;
    let mut branch = None;

    if use_worktree {
        let wt_name = make_worktree_name(race_id, &cand.id);
        let script = acc_core::worktree::add_script_with(
            base_cwd,
            &wt_name,
            worktree_base,
            None,
            worktree_fetch,
        );
        let out = host
            .exec(&script, b"")
            .await
            .and_then(acc_ssh::Output::ok)
            .map_err(|e| format!("worktree add {wt_name}: {e}"))?;
        let (wt_dir, wt_branch) = acc_core::worktree::parse_add(&out.stdout_str())
            .ok_or("unexpected output from worktree add")?;
        run_cwd = wt_dir.clone();
        worktree = Some(wt_name);
        worktree_dir = Some(wt_dir);
        branch = Some(wt_branch);
    }

    let mut attachments = Vec::new();
    for img in attach_images {
        attachments.push(read_image_attachment(img)?);
    }

    labels.insert("acc_race".into(), race_id.to_owned());
    labels.insert("acc_race_candidate".into(), cand.id.clone());

    let launcher = if cand.program.is_some() || !cand.launcher_args.is_empty() {
        Some(Launcher {
            program: cand.program.clone(),
            prefix: Vec::new(),
            args: cand.launcher_args.clone(),
        })
    } else {
        None
    };

    let req = LaunchRequest {
        harness: Some(harness),
        cwd: run_cwd.clone(),
        model: cand.requested_model.clone(),
        permission: cand.permission.clone(),
        agent: cand.agent.clone(),
        title: Some(format!("race:{race_id}:{}", cand.id)),
        prompt: Some(prompt.to_owned()),
        attachments,
        labels,
        launcher,
        worktree: worktree.clone(),
        sandbox,
        require_sandbox,
        system_prompt,
        ask_for_plan,
        account: cand.account.clone(),
        spend_cap,
        ..Default::default()
    };

    let recorder = WireRecorder::create(&rec_dir)?;
    let client_tag = format!("race{}", std::process::id());
    let mut managed =
        ManagedSession::launch(host.clone(), &session_id, req, &client_tag, Some(recorder)).await?;

    if let Some(pol) = policy {
        let updates = managed.session_mut().set_policy(Some(pol));
        managed.flush_transmit().await?;
        if let Some(rec) = managed.recorder_mut() {
            rec.record_updates(&updates);
        }
    }

    let deadline = Instant::now() + Duration::from_secs(timeout_sec);
    let mut status = CandidateStatus::Done;
    let mut error_notes: Vec<String> = Vec::new();
    let mut saw_turn_completed = false;
    let mut started_model: Option<String> = None;

    loop {
        let now = Instant::now();
        if now >= deadline {
            status = CandidateStatus::TimedOut;
            error_notes.push(format!("timed out after {timeout_sec}s"));
            break;
        }
        let rem = deadline.saturating_duration_since(now);
        match managed.next(Some(rem)).await {
            Ok(PollResult::Updates(updates)) => {
                let mut stop_now = false;
                for u in &updates {
                    match &u.event {
                        Event::SessionStarted { model: Some(m), .. } if !m.trim().is_empty() => {
                            started_model = Some(m.clone());
                        }
                        Event::AuthRequired { message, .. } => {
                            status = CandidateStatus::AuthRequired;
                            error_notes.push(message.clone());
                            stop_now = true;
                        }
                        Event::StateChanged(st) => match st.state {
                            RunState::Blocked {
                                kind: BlockKind::Auth,
                            } => {
                                status = CandidateStatus::AuthRequired;
                                if let Some(msg) = &st.message {
                                    error_notes.push(msg.clone());
                                }
                                stop_now = true;
                            }
                            RunState::Error => {
                                if let Some(msg) = &st.message {
                                    error_notes.push(msg.clone());
                                }
                            }
                            _ => {}
                        },
                        Event::Notice { message } => {
                            error_notes.push(message.clone());
                        }
                        Event::TurnCompleted if !u.replay => {
                            saw_turn_completed = true;
                            stop_now = true;
                        }
                        _ => {}
                    }
                }
                if stop_now {
                    break;
                }
            }
            Ok(PollResult::Exited(code, _)) => {
                if !saw_turn_completed && code != Some(0) {
                    status = CandidateStatus::Failed;
                    error_notes.push(format!(
                        "harness exited with code {}",
                        code.map_or_else(|| "signal".to_owned(), |c| c.to_string())
                    ));
                }
                break;
            }
            Ok(PollResult::TimedOut) => {
                status = CandidateStatus::TimedOut;
                error_notes.push(format!("timed out after {timeout_sec}s"));
                break;
            }
            Err(e) => {
                status = CandidateStatus::Failed;
                error_notes.push(e);
                break;
            }
        }
    }

    managed.capture_stderr_to_recorder().await;
    let resolved_model = managed
        .session()
        .options()
        .iter()
        .find(|o| o.id == OptionId::Model)
        .and_then(|o| o.current.clone())
        .or(started_model)
        .or_else(|| managed.session().spec().model.clone());
    let turns = managed
        .session()
        .transcript()
        .items()
        .iter()
        .filter(|i| i.kind == ItemKind::AgentMessage)
        .count();
    let usage_val = managed.session().usage().clone();
    let usage = if usage_val.input_tokens.is_some()
        || usage_val.output_tokens.is_some()
        || usage_val.cost_usd.is_some()
    {
        Some(usage_val)
    } else {
        None
    };

    if !managed.is_exited() {
        let _ = managed.stop().await;
    }
    if !keep_sessions {
        let _ = managed.remove().await;
    }

    // Capture unified git diff from the worktree (even if timed out, partial edits may exist).
    let (diff_files, diff_added, diff_removed, diff_path) = if let Some(wt) = worktree.as_deref() {
        let diff_script = acc_core::worktree::diff_script(wt);
        match host.exec(&diff_script, b"").await {
            Ok(out) if out.code == Some(0) => {
                let text = out.stdout_str();
                let parsed = parse_unified(&text, "");
                let added: usize = parsed.iter().map(|f| f.added as usize).sum();
                let removed: usize = parsed.iter().map(|f| f.removed as usize).sum();
                let files = parsed.len();
                let p = cand_dir.join("diff.patch");
                let _ = fs::write(&p, &text);
                (files, added, removed, Some(p.to_string_lossy().into_owned()))
            }
            _ => (0, 0, 0, None),
        }
    } else {
        (0, 0, 0, None)
    };

    // Run optional per-worktree verifier command when the candidate wasn't auth-blocked.
    let verify = if let Some(cmd) = verify_cmd
        && status != CandidateStatus::AuthRequired
    {
        Some(
            run_verifier(
                host,
                &run_cwd,
                cmd,
                verify_timeout_sec,
                &cand_dir,
                &cand.id,
                worktree.as_deref(),
            )
            .await,
        )
    } else {
        None
    };

    let error = if error_notes.is_empty() {
        None
    } else {
        Some(error_notes.join(" | "))
    };

    Ok(CandidateOutcome {
        status,
        session_id,
        worktree,
        worktree_dir,
        branch,
        resolved_model,
        turns,
        usage,
        diff_files,
        diff_added,
        diff_removed,
        diff_path,
        verify,
        error,
    })
}

async fn run_verifier(
    host: &Arc<Host>,
    cwd: &str,
    cmd: &str,
    timeout_sec: u64,
    cand_dir: &Path,
    cand_id: &str,
    worktree: Option<&str>,
) -> VerifyResult {
    let stdout_file = cand_dir.join("verify.stdout.log");
    let stderr_file = cand_dir.join("verify.stderr.log");
    let script = format!(
        "cd {} || exit 2\n\
         export ACC_RACE_CANDIDATE={}\n\
         export ACC_RACE_WORKTREE={}\n\
         export ACC_RACE_OUT={}\n\
         {cmd}\n",
        acc_core::shell::quote(cwd),
        acc_core::shell::quote(cand_id),
        acc_core::shell::quote(worktree.unwrap_or("")),
        acc_core::shell::quote(&cand_dir.to_string_lossy()),
    );

    let start = Instant::now();
    let res = tokio::time::timeout(Duration::from_secs(timeout_sec), host.exec(&script, b"")).await;
    let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

    match res {
        Ok(Ok(out)) => {
            let _ = fs::write(&stdout_file, &out.stdout);
            let _ = fs::write(&stderr_file, &out.stderr);
            VerifyResult {
                exit_code: out.code.map(|c| c as i32),
                passed: out.code == Some(0),
                timed_out: false,
                duration_ms,
                stdout_path: stdout_file.to_string_lossy().into_owned(),
                stderr_path: stderr_file.to_string_lossy().into_owned(),
            }
        }
        Ok(Err(e)) => {
            let _ = fs::write(&stdout_file, "");
            let _ = fs::write(&stderr_file, e.to_string());
            VerifyResult {
                exit_code: None,
                passed: false,
                timed_out: false,
                duration_ms,
                stdout_path: stdout_file.to_string_lossy().into_owned(),
                stderr_path: stderr_file.to_string_lossy().into_owned(),
            }
        }
        Err(_) => {
            let _ = fs::write(&stdout_file, "");
            let _ = fs::write(&stderr_file, format!("verifier timed out after {timeout_sec}s\n"));
            VerifyResult {
                exit_code: Some(124),
                passed: false,
                timed_out: true,
                duration_ms,
                stdout_path: stdout_file.to_string_lossy().into_owned(),
                stderr_path: stderr_file.to_string_lossy().into_owned(),
            }
        }
    }
}

fn load_entries(
    cli_entries: &[String],
    roster_path: Option<&str>,
    only: Option<&str>,
    default_permission: Option<&str>,
) -> Result<Vec<RosterEntry>, String> {
    let mut all = Vec::new();
    if let Some(path) = roster_path {
        let text = fs::read_to_string(path).map_err(|e| format!("read roster {path}: {e}"))?;
        let parsed = parse_roster_json(&text)?;
        all.extend(parsed.into_iter().filter(|e| e.enabled));
    }
    for raw in cli_entries {
        all.push(parse_entry_spec(raw)?);
    }

    if let Some(filter_raw) = only {
        let wanted: HashSet<String> = filter_raw
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        all.retain(|e| wanted.contains(&e.id));
    }

    // Validate harnesses, ensure unique clean ids, and apply default permission fallback.
    let mut seen = HashSet::new();
    for entry in &mut all {
        let h = parse_harness(&entry.harness)?;
        entry.harness = short_name(h);
        if entry.permission.is_none() {
            entry.permission = default_permission.map(str::to_owned);
        }
        let base_id = if entry.id.trim().is_empty() {
            default_entry_id(&entry.harness, entry.model.as_deref())
        } else {
            sanitize_id(&entry.id)
        };
        let mut unique = base_id.clone();
        let mut n = 2usize;
        while !seen.insert(unique.clone()) {
            unique = format!("{base_id}-{n}");
            n += 1;
        }
        entry.id = unique;
    }

    Ok(all)
}

/// Parses `--entry` strings: `harness`, `harness:model`, or `id=harness:model`.
pub fn parse_entry_spec(raw: &str) -> Result<RosterEntry, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty --entry specification".into());
    }
    let (explicit_id, rest) = match raw.split_once('=') {
        Some((id, rhs)) if !id.is_empty() && !id.contains(':') => (Some(id.trim()), rhs.trim()),
        _ => (None, raw),
    };
    let (harness_str, model) = match rest.split_once(':') {
        Some((h, m)) if !m.trim().is_empty() => (h.trim(), Some(m.trim().to_owned())),
        Some((h, _)) => (h.trim(), None),
        None => (rest, None),
    };
    let h = parse_harness(harness_str)?;
    let canonical = short_name(h);
    let id = explicit_id
        .map(sanitize_id)
        .unwrap_or_else(|| default_entry_id(&canonical, model.as_deref()));
    Ok(RosterEntry {
        id,
        label: None,
        harness: canonical,
        model,
        permission: None,
        agent: None,
        account: None,
        launcher_args: Vec::new(),
        program: None,
        enabled: true,
    })
}

/// Parses a roster JSON file: bare array `[...]`, `{ "entries": [...] }`, or `{ "competitors": [...] }`.
pub fn parse_roster_json(text: &str) -> Result<Vec<RosterEntry>, String> {
    let val: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("invalid roster JSON: {e}"))?;
    let arr = if val.is_array() {
        val
    } else if let Some(v) = val.get("entries") {
        v.clone()
    } else if let Some(v) = val.get("competitors") {
        v.clone()
    } else {
        return Err("roster JSON must be an array or an object with 'entries' or 'competitors'".into());
    };
    serde_json::from_value(arr).map_err(|e| format!("invalid roster entries: {e}"))
}

fn default_entry_id(harness: &str, model: Option<&str>) -> String {
    match model {
        Some(m) => {
            let tail = m.rsplit('/').next().unwrap_or(m);
            sanitize_id(&format!("{harness}-{tail}"))
        }
        None => sanitize_id(harness),
    }
}

fn sanitize_id(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "entry".to_owned()
    } else {
        trimmed.chars().take(40).collect()
    }
}

fn make_race_id(name: Option<&str>) -> String {
    let ms = now_ms();
    let suffix = format!("{:x}", ms & 0xffff_ffff);
    match name.map(sanitize_id).filter(|s| !s.is_empty()) {
        Some(slug) => format!("race-{slug}-{suffix}"),
        None => format!("race-{suffix}"),
    }
}

fn make_worktree_name(race_id: &str, cand_id: &str) -> String {
    // Worktree names must match `[A-Za-z0-9_-]{1,64}`.
    let r_tail: String = race_id
        .chars()
        .rev()
        .take(18)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let raw = format!("r_{r_tail}_{cand_id}");
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(60)
        .collect()
}

fn slot_label(slot: usize) -> String {
    if slot < SLOT_LETTERS.len() {
        format!("Candidate {}", SLOT_LETTERS[slot] as char)
    } else {
        format!("Candidate {}", slot + 1)
    }
}

fn shuffled_slots(n: usize) -> Vec<usize> {
    let mut slots: Vec<usize> = (0..n).collect();
    let mut seed = os_random_u64();
    for i in (1..n).rev() {
        // SplitMix64 step seeded from /dev/urandom
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let j = usize::try_from(z % ((i + 1) as u64)).unwrap_or(0);
        slots.swap(i, j);
    }
    slots
}

fn os_random_u64() -> u64 {
    #[cfg(unix)]
    {
        use std::io::Read as _;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let mut buf = [0u8; 8];
            if f.read_exact(&mut buf).is_ok() {
                return u64::from_le_bytes(buf);
            }
        }
    }
    now_ms() ^ (u64::from(std::process::id()) << 32)
}

fn resolve_candidate_selector(manifest: &RaceManifest, selector: &str) -> Result<usize, String> {
    let q = selector.trim();
    if let Some(i) = manifest.candidates.iter().position(|c| c.id.eq_ignore_ascii_case(q)) {
        return Ok(i);
    }
    if let Some(i) = manifest
        .candidates
        .iter()
        .position(|c| c.blind_label.eq_ignore_ascii_case(q))
    {
        return Ok(i);
    }
    // Single letter A..Z -> blind slot 0..25
    if q.len() == 1 {
        let ch = q.as_bytes()[0].to_ascii_uppercase();
        if ch.is_ascii_uppercase() {
            let slot = usize::from(ch - b'A');
            if let Some(i) = manifest.candidates.iter().position(|c| c.blind_slot == slot) {
                return Ok(i);
            }
        }
    }
    // 1-based slot number
    if let Ok(num) = q.parse::<usize>()
        && num >= 1
    {
        let slot = num - 1;
        if let Some(i) = manifest.candidates.iter().position(|c| c.blind_slot == slot) {
            return Ok(i);
        }
    }
    Err(format!(
        "candidate {selector:?} not found (use blind slot A..Z, 1..N, or candidate id)"
    ))
}

fn write_manifest(out_dir: &Path, manifest: &RaceManifest) -> Result<(), String> {
    let path = out_dir.join("race.json");
    let tmp = out_dir.join("race.json.tmp");
    let json = serde_json::to_string_pretty(manifest).map_err(|e| format!("serialize race.json: {e}"))?;
    fs::write(&tmp, json).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, &path).map_err(|e| format!("rename {}: {e}", path.display()))
}

fn read_manifest(out_dir: &Path) -> Result<RaceManifest, String> {
    let path = out_dir.join("race.json");
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
}

/// Produces a JSON view of `manifest` with model/harness/cost/latency redacted when `blind && !revealed`.
pub fn public_manifest_json(manifest: &RaceManifest) -> serde_json::Value {
    if !manifest.blind || manifest.revealed {
        return serde_json::to_value(manifest).unwrap_or(serde_json::Value::Null);
    }
    let mut cands: Vec<&RaceCandidate> = manifest.candidates.iter().collect();
    cands.sort_by_key(|c| c.blind_slot);
    let redacted: Vec<serde_json::Value> = cands
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "blind_slot": c.blind_slot,
                "blind_label": c.blind_label,
                "status": c.status,
                "diff_files": c.diff_files,
                "diff_added": c.diff_added,
                "diff_removed": c.diff_removed,
                "diff_path": c.diff_path,
                "verify": c.verify,
            })
        })
        .collect();
    serde_json::json!({
        "schema_version": manifest.schema_version,
        "race_id": manifest.race_id,
        "created_at_ms": manifest.created_at_ms,
        "cwd": manifest.cwd,
        "blind": true,
        "revealed": false,
        "verify_cmd": manifest.verify_cmd,
        "candidates": redacted,
    })
}

fn output_manifest(manifest: &RaceManifest, out_dir: &Path, json: bool) -> Result<(), String> {
    if json {
        let val = public_manifest_json(manifest);
        let text = serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?;
        println!("{text}");
        return Ok(());
    }

    let mut ordered: Vec<&RaceCandidate> = manifest.candidates.iter().collect();
    ordered.sort_by_key(|c| c.blind_slot);
    let hide = manifest.blind && !manifest.revealed;

    println!(
        "Race {} ({}) — {}",
        manifest.race_id,
        if hide { "BLIND" } else { "REVEALED" },
        out_dir.display()
    );
    if hide {
        println!(
            "{:<14} {:<14} {:<16} {:<10}",
            "Slot", "Status", "Diff", "Verify"
        );
        for c in ordered {
            let diff = format!("{}f +{}/-{}", c.diff_files, c.diff_added, c.diff_removed);
            let ver = match &c.verify {
                Some(v) if v.passed => "PASS",
                Some(v) if v.timed_out => "TIMEOUT",
                Some(_) => "FAIL",
                None => "-",
            };
            println!(
                "{:<14} {:<14} {:<16} {:<10}",
                c.blind_label,
                format_status(c.status),
                diff,
                ver
            );
        }
        println!(
            "\nReveal identities: acc race reveal {}  |  Pick winner: acc race pick {} A --merge",
            out_dir.display(),
            out_dir.display()
        );
    } else {
        println!(
            "{:<12} {:<24} {:<10} {:<12} {:<16} {:<8} {:<8} {:<8}",
            "Slot", "Entry (Model)", "Harness", "Status", "Diff", "Verify", "Time", "Cost"
        );
        for c in ordered {
            let model = c
                .resolved_model
                .as_deref()
                .or(c.requested_model.as_deref())
                .unwrap_or("default");
            let name = format!("{} ({})", c.id, truncate(model, 16));
            let diff = format!("{}f +{}/-{}", c.diff_files, c.diff_added, c.diff_removed);
            let ver = match &c.verify {
                Some(v) if v.passed => "PASS",
                Some(v) if v.timed_out => "TIMEOUT",
                Some(_) => "FAIL",
                None => "-",
            };
            let time = format!("{:.1}s", c.wall_clock_ms as f64 / 1000.0);
            let cost = c
                .usage
                .as_ref()
                .and_then(|u| u.cost_usd)
                .map_or_else(|| "-".to_owned(), |v| format!("${v:.3}"));
            let picked_mark = if manifest
                .picked
                .as_ref()
                .is_some_and(|p| p.candidate_id == c.id)
            {
                " *"
            } else {
                ""
            };
            println!(
                "{:<12} {:<24} {:<10} {:<12} {:<16} {:<8} {:<8} {:<8}{picked_mark}",
                c.blind_label,
                truncate(&name, 23),
                c.harness,
                format_status(c.status),
                diff,
                ver,
                time,
                cost
            );
        }
    }
    Ok(())
}

fn format_status(s: CandidateStatus) -> &'static str {
    match s {
        CandidateStatus::Queued => "queued",
        CandidateStatus::Running => "running",
        CandidateStatus::Done => "done",
        CandidateStatus::Failed => "failed",
        CandidateStatus::TimedOut => "timed_out",
        CandidateStatus::AuthRequired => "auth_required",
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn load_policy(inline: Option<&str>, file: Option<&str>) -> Result<Option<Policy>, String> {
    match (inline, file) {
        (Some(_), Some(_)) => Err("pass either --policy or --policy-file, not both".into()),
        (Some(raw), None) => serde_json::from_str(raw)
            .map(Some)
            .map_err(|e| format!("invalid --policy JSON: {e}")),
        (None, Some(path)) => {
            let text = fs::read_to_string(path).map_err(|e| format!("read policy {path}: {e}"))?;
            serde_json::from_str(&text)
                .map(Some)
                .map_err(|e| format!("invalid policy JSON in {path}: {e}"))
        }
        (None, None) => Ok(None),
    }
}

fn build_sandbox(
    preset_raw: Option<&str>,
    write: &[String],
    hide: &[String],
    show_credentials: bool,
    require_sandbox: bool,
) -> Result<Option<Sandbox>, String> {
    let on = preset_raw.is_some()
        || !write.is_empty()
        || !hide.is_empty()
        || show_credentials
        || require_sandbox;
    if !on {
        return Ok(None);
    }
    let preset = match preset_raw.unwrap_or("workspace") {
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
        write: write.to_vec(),
        hide: hide.to_vec(),
        show_credentials,
    }))
}

fn parse_spend_cap(s: &str) -> Result<SpendCap, String> {
    let (amt, unit) = s
        .split_once(':')
        .ok_or_else(|| format!("spend cap must be AMOUNT:usd or AMOUNT:credits, got {s:?}"))?;
    let amount: f64 = amt
        .trim()
        .parse()
        .map_err(|_| format!("invalid spend cap amount {amt:?}"))?;
    if !amount.is_finite() || amount <= 0.0 {
        return Err(format!("spend cap amount must be positive, got {amount}"));
    }
    let unit = match unit.trim().to_ascii_lowercase().as_str() {
        "usd" | "dollars" | "$" => SpendUnit::Usd,
        "credits" | "credit" => SpendUnit::Credits,
        other => return Err(format!("unknown spend cap unit {other:?} (expected usd or credits)")),
    };
    Ok(SpendCap { amount, unit })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_entry_specs_in_all_forms() {
        let a = parse_entry_spec("claude").unwrap();
        assert_eq!(a.harness, "claude");
        assert_eq!(a.model, None);
        assert_eq!(a.id, "claude");

        let b = parse_entry_spec("opencode:opencode-go/glm-5.3").unwrap();
        assert_eq!(b.harness, "opencode");
        assert_eq!(b.model.as_deref(), Some("opencode-go/glm-5.3"));
        assert_eq!(b.id, "opencode-glm-5-3");

        let c = parse_entry_spec("fast=vibe:mistral-5-nano").unwrap();
        assert_eq!(c.id, "fast");
        assert_eq!(c.harness, "vibe");
        assert_eq!(c.model.as_deref(), Some("mistral-5-nano"));
    }

    #[test]
    fn parses_roster_json_shapes() {
        let bare = r#"[{"harness":"claude","model":"opus"},{"harness":"vibe","model":"mistral-5-nano"}]"#;
        assert_eq!(parse_roster_json(bare).unwrap().len(), 2);

        let wrapped = r#"{"competitors":[{"id":"a","harness":"codex","model":"gpt-6.3-astra","enabled":true},{"id":"b","harness":"claude","enabled":false}]}"#;
        let entries = parse_roster_json(wrapped).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].enabled);
        assert!(!entries[1].enabled);
    }

    #[test]
    fn shuffled_slots_is_a_valid_permutation() {
        let mut s = shuffled_slots(9);
        s.sort_unstable();
        assert_eq!(s, (0..9).collect::<Vec<_>>());
    }

    #[test]
    fn resolves_candidate_by_slot_letter_number_and_id() {
        let manifest = RaceManifest {
            schema_version: 1,
            race_id: "race-test".into(),
            created_at_ms: 0,
            cwd: "/tmp".into(),
            host_dest: "localhost".into(),
            blind: true,
            revealed: false,
            prompt: "hi".into(),
            system_prompt: None,
            attach_images: Vec::new(),
            ask_for_plan: false,
            verify_cmd: None,
            verify_timeout_sec: 120,
            timeout_sec: 300,
            concurrency: 2,
            use_worktree: true,
            worktree_base: None,
            worktree_fetch: false,
            sandbox: None,
            require_sandbox: false,
            policy: None,
            spend_cap: None,
            keep_sessions: false,
            labels: BTreeMap::new(),
            candidates: vec![
                RaceCandidate {
                    id: "claude-opus".into(),
                    label: "Claude Opus".into(),
                    blind_slot: 1,
                    blind_label: "Candidate B".into(),
                    harness: "claude".into(),
                    requested_model: Some("opus".into()),
                    resolved_model: Some("claude-opus-5-6".into()),
                    permission: None,
                    agent: None,
                    account: None,
                    launcher_args: Vec::new(),
                    program: None,
                    status: CandidateStatus::Done,
                    session_id: None,
                    worktree: None,
                    worktree_dir: None,
                    branch: None,
                    wall_clock_ms: 1234,
                    turns: 1,
                    usage: None,
                    diff_files: 1,
                    diff_added: 10,
                    diff_removed: 2,
                    diff_path: None,
                    verify: None,
                    error: None,
                    record_dir: "/tmp/rec".into(),
                },
                RaceCandidate {
                    id: "vibe-nano".into(),
                    label: "Mistral 5 Nano".into(),
                    blind_slot: 0,
                    blind_label: "Candidate A".into(),
                    harness: "vibe".into(),
                    requested_model: Some("mistral-5-nano".into()),
                    resolved_model: Some("mistral-5-0-nano".into()),
                    permission: None,
                    agent: None,
                    account: None,
                    launcher_args: Vec::new(),
                    program: None,
                    status: CandidateStatus::Done,
                    session_id: None,
                    worktree: None,
                    worktree_dir: None,
                    branch: None,
                    wall_clock_ms: 900,
                    turns: 1,
                    usage: None,
                    diff_files: 1,
                    diff_added: 5,
                    diff_removed: 0,
                    diff_path: None,
                    verify: None,
                    error: None,
                    record_dir: "/tmp/rec2".into(),
                },
            ],
            picked: None,
        };

        assert_eq!(resolve_candidate_selector(&manifest, "A").unwrap(), 1);
        assert_eq!(resolve_candidate_selector(&manifest, "b").unwrap(), 0);
        assert_eq!(resolve_candidate_selector(&manifest, "1").unwrap(), 1);
        assert_eq!(resolve_candidate_selector(&manifest, "Candidate B").unwrap(), 0);
        assert_eq!(resolve_candidate_selector(&manifest, "claude-opus").unwrap(), 0);

        // Blind JSON must redact model, harness, and cost before reveal.
        let redacted = public_manifest_json(&manifest).to_string();
        assert!(!redacted.contains("claude-opus"));
        assert!(!redacted.contains("mistral-5-nano"));
        assert!(redacted.contains("Candidate A"));
        assert!(redacted.contains("Candidate B"));
    }
}
