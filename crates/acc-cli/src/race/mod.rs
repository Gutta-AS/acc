//! `acc race`: run multiple `(harness, model)` entries concurrently on the
//! same task in isolated git worktrees, run an optional per-worktree verifier,
//! capture diffs + full wire recordings into a portable Run Bundle (`race.json`),
//! retry failed entries, and merge/pick a winner cleanly.
//!
//! Split into three single-responsibility modules:
//! - [`mod@self`]: CLI args, subcommands, and `acc-flow` batch bridge.
//! - [`roster`]: `--entry` / `--roster` parsing and blind slot shuffling.
//! - [`manifest`]: `race.json` schema, blind redaction, selector matching, and tables.

mod manifest;
mod roster;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use acc_core::harness::Launcher;
use acc_flow::presets::{RaceCompetitor, race as race_node};
use acc_flow::runner::{FlowRunner, GateDecision, RunnerConfig, RunnerEvent};
use acc_flow::{AgentDefaults, AgentFailureKind, FlowEngine, TaskOutcome, Workflow, template};
use clap::{Args, Subcommand};

use crate::host::{HostArgs, Target, now_ms, parse_harness, parse_kv, read_image_attachment};
use crate::launch_args::{load_policy, parse_sandbox, parse_spend_cap};

use manifest::{
    CandidateStatus, PickedRecord, RACE_SCHEMA_VERSION, RaceCandidate, RaceManifest, VerifyResult,
    candidate_display_name, format_candidate_summary, output_manifest, read_manifest,
    resolve_candidate_selector, write_manifest,
};
use roster::{load_entries, make_race_id, make_worktree_name, shuffled_slots, slot_label};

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
        (None, Some(path)) => fs::read_to_string(path).map_err(|e| format!("read prompt {path}: {e}"))?,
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
    let sandbox = parse_sandbox(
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
    fs::write(out_dir.join("prompt.txt"), &prompt).map_err(|e| format!("write prompt.txt: {e}"))?;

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
                || (args.include_verify_failed && c.verify.as_ref().is_some_and(|v| !v.passed))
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
    eprintln!(
        "acc race: discarded {removed} worktree(s) for {}",
        manifest.race_id
    );
    Ok(ExitCode::SUCCESS)
}

#[derive(Debug, Clone, Copy)]
enum RaceStepRole {
    Worktree(usize),
    Agent(usize),
    Verify(usize),
}

fn execute_batch(
    target: &Target,
    out_dir: &Path,
    mut manifest: RaceManifest,
    indices: Vec<usize>,
    print_progress: bool,
) -> Result<RaceManifest, String> {
    let mut attachments = Vec::new();
    for img in &manifest.attach_images {
        attachments.push(read_image_attachment(img)?);
    }

    let mut step_roles: BTreeMap<String, RaceStepRole> = BTreeMap::new();
    let mut artifact_dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut competitors = Vec::with_capacity(indices.len());
    for idx in indices {
        let cand = &manifest.candidates[idx];
        let harness = parse_harness(&cand.harness)?;
        let cand_dir = out_dir.join("candidates").join(&cand.id);
        let wt_name = manifest
            .use_worktree
            .then(|| make_worktree_name(&manifest.race_id, &cand.id));

        let launcher = if cand.program.is_some() || !cand.launcher_args.is_empty() {
            Some(Launcher {
                program: cand.program.clone(),
                prefix: Vec::new(),
                args: cand.launcher_args.clone(),
            })
        } else {
            None
        };

        let mut labels = manifest.labels.clone();
        labels.insert("acc_race".into(), manifest.race_id.clone());
        labels.insert("acc_race_candidate".into(), cand.id.clone());

        let mut verify_env = BTreeMap::new();
        verify_env.insert("ACC_RACE_CANDIDATE".into(), cand.id.clone());
        verify_env.insert("ACC_RACE_WORKTREE".into(), wt_name.clone().unwrap_or_default());
        verify_env.insert("ACC_RACE_OUT".into(), cand_dir.to_string_lossy().into_owned());

        let wt_step_id = format!("{}__wt", cand.id);
        let verify_step_id = format!("{}__verify", cand.id);
        step_roles.insert(cand.id.clone(), RaceStepRole::Agent(idx));
        step_roles.insert(wt_step_id.clone(), RaceStepRole::Worktree(idx));
        step_roles.insert(verify_step_id.clone(), RaceStepRole::Verify(idx));
        artifact_dirs.insert(cand.id.clone(), cand_dir.clone());
        artifact_dirs.insert(wt_step_id, cand_dir.clone());
        artifact_dirs.insert(verify_step_id, cand_dir);

        competitors.push(RaceCompetitor {
            id: cand.id.clone(),
            harness,
            model: cand.requested_model.clone(),
            permission: cand.permission.clone(),
            agent: cand.agent.clone(),
            account: cand.account.clone(),
            launcher,
            worktree_name: wt_name,
            verify_env,
            labels,
        });
    }

    let mut defaults = AgentDefaults::default()
        .timeout_secs(manifest.timeout_sec)
        .require_sandbox(manifest.require_sandbox)
        .worktree_fetch(manifest.worktree_fetch);
    if let Some(sb) = manifest.sandbox.clone() {
        defaults = defaults.sandbox(sb);
    }
    if let Some(pol) = manifest.policy.clone() {
        defaults = defaults.policy(pol);
    }
    if let Some(cap) = manifest.spend_cap {
        defaults = defaults.spend_cap(cap);
    }
    if let Some(base) = manifest.worktree_base.clone() {
        defaults = defaults.worktree_base(base);
    }

    let verify = manifest
        .verify_cmd
        .as_deref()
        .map(|cmd| (template::escape_literal(cmd), manifest.verify_timeout_sec));
    let root = race_node(
        "race",
        competitors,
        template::escape_literal(&manifest.prompt),
        manifest.system_prompt.as_deref().map(template::escape_literal),
        attachments,
        manifest.ask_for_plan,
        manifest.use_worktree,
        manifest.worktree_base.clone(),
        manifest.worktree_fetch,
        verify,
        manifest.concurrency.max(1),
    );

    let wf = Workflow::builder(&manifest.race_id).defaults(defaults).root(root);
    let engine = FlowEngine::new(&manifest.race_id, wf, BTreeMap::new()).map_err(|e| e.to_string())?;

    let mut cfg = RunnerConfig::new(&manifest.cwd);
    cfg.out_dir = Some(out_dir.to_path_buf());
    cfg.artifact_dirs = artifact_dirs;
    cfg.write_report = false;
    cfg.record_wire = true;
    cfg.keep_sessions = manifest.keep_sessions;
    cfg.default_timeout_secs = manifest.timeout_sec;
    cfg.auto_approve_gates = true;

    let blind = manifest.blind;
    let timeout_sec = manifest.timeout_sec;
    let use_worktree = manifest.use_worktree;
    let has_verify = manifest.verify_cmd.is_some();

    target
        .block_on(FlowRunner::run(
            engine,
            target.host().clone(),
            cfg,
            |ev| match ev {
                RunnerEvent::ActionDispatched { step_id, kind, .. } => {
                    let start_idx = match step_roles.get(&step_id) {
                        Some(RaceStepRole::Worktree(idx)) if kind == "worktree" => Some(*idx),
                        Some(RaceStepRole::Agent(idx)) if !use_worktree => Some(*idx),
                        _ => None,
                    };
                    let Some(idx) = start_idx else {
                        return;
                    };
                    manifest.candidates[idx].status = CandidateStatus::Running;
                    let _ = write_manifest(out_dir, &manifest);
                    if print_progress {
                        let name = candidate_display_name(&manifest.candidates[idx], blind);
                        eprintln!("  [{name}] starting...");
                    }
                }
                RunnerEvent::TaskFinished {
                    step_id,
                    wall_ms,
                    failure_kind,
                    error,
                    outcome,
                    ..
                } => {
                    let (Some(&role), Some(out)) = (step_roles.get(&step_id), outcome) else {
                        return;
                    };
                    let (idx, print_done) = match (role, *out) {
                        (RaceStepRole::Worktree(idx), TaskOutcome::WorktreePrepared { worktree }) => {
                            let c = &mut manifest.candidates[idx];
                            c.worktree = Some(worktree.name);
                            c.worktree_dir = worktree.cwd;
                            c.branch = Some(worktree.branch);
                            (idx, false)
                        }
                        (RaceStepRole::Worktree(idx), TaskOutcome::WorktreeFailed { error }) => {
                            let c = &mut manifest.candidates[idx];
                            c.status = CandidateStatus::Failed;
                            c.error = Some(error);
                            (idx, true)
                        }
                        (RaceStepRole::Worktree(idx), TaskOutcome::DiffCaptured { diff }) => {
                            let c = &mut manifest.candidates[idx];
                            if let Some(d) = diff {
                                c.diff_files = d.files;
                                c.diff_added = d.added;
                                c.diff_removed = d.removed;
                                c.diff_path = d.path;
                            }
                            (idx, true)
                        }
                        (
                            RaceStepRole::Agent(idx),
                            TaskOutcome::AgentCompleted {
                                session_id,
                                resolved_model,
                                turns,
                                duration_ms,
                                usage,
                                ..
                            },
                        ) => {
                            let c = &mut manifest.candidates[idx];
                            c.status = CandidateStatus::Done;
                            c.wall_clock_ms = duration_ms.max(wall_ms);
                            c.session_id = session_id;
                            c.resolved_model = resolved_model;
                            c.turns = turns;
                            c.usage = usage;
                            c.error = None;
                            (idx, !use_worktree && !has_verify)
                        }
                        (
                            RaceStepRole::Agent(idx),
                            TaskOutcome::AgentFailed {
                                error: err,
                                kind,
                                session_id,
                                resolved_model,
                                turns,
                                duration_ms,
                                usage,
                            },
                        ) => {
                            let c = &mut manifest.candidates[idx];
                            let effective = failure_kind.unwrap_or(kind);
                            c.status = match effective {
                                AgentFailureKind::AuthRequired => CandidateStatus::AuthRequired,
                                AgentFailureKind::TimedOut => CandidateStatus::TimedOut,
                                AgentFailureKind::Error => CandidateStatus::Failed,
                            };
                            c.wall_clock_ms = duration_ms.max(wall_ms);
                            c.session_id = session_id;
                            c.resolved_model = resolved_model;
                            c.turns = turns;
                            c.usage = usage;
                            c.error = Some(err);
                            (idx, !use_worktree)
                        }
                        (
                            RaceStepRole::Verify(idx),
                            TaskOutcome::ShellCompleted {
                                exit_code,
                                timed_out,
                                duration_ms,
                                stdout_path,
                                stderr_path,
                                ..
                            },
                        ) => {
                            let c = &mut manifest.candidates[idx];
                            c.verify = Some(VerifyResult {
                                exit_code,
                                passed: exit_code == Some(0) && !timed_out,
                                timed_out,
                                duration_ms,
                                stdout_path: stdout_path.unwrap_or_default(),
                                stderr_path: stderr_path.unwrap_or_default(),
                            });
                            (idx, !use_worktree)
                        }
                        (
                            RaceStepRole::Worktree(idx)
                            | RaceStepRole::Agent(idx)
                            | RaceStepRole::Verify(idx),
                            _,
                        ) => {
                            let c = &mut manifest.candidates[idx];
                            c.status = CandidateStatus::Failed;
                            c.error = error;
                            (idx, !use_worktree)
                        }
                    };

                    if print_done && print_progress {
                        let c = &manifest.candidates[idx];
                        let name = candidate_display_name(c, blind);
                        eprintln!("  [{name}] {}", format_candidate_summary(c, blind, timeout_sec));
                    }
                    let _ = write_manifest(out_dir, &manifest);
                }
                RunnerEvent::FlowStarted { .. }
                | RunnerEvent::StepSessionUpdate { .. }
                | RunnerEvent::MergeWorktree { .. }
                | RunnerEvent::FlowFinished { .. } => {}
            },
            |_| GateDecision {
                approved: true,
                feedback: None,
            },
        ))
        .map_err(|e| e.to_string())?;

    write_manifest(out_dir, &manifest)?;
    Ok(manifest)
}
