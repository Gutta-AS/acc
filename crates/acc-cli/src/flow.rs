//! `acc flow`: validate, run, and inspect composable multi-agent workflows
//! powered by `acc-flow`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use acc_flow::runner::{FlowRunReport, FlowRunner, GateDecision, RunnerConfig, RunnerEvent};
use acc_flow::{FlowEngine, FlowStatus, GateTask, Node, NodeStatus, Workflow};
use clap::{Args, Subcommand};
use serde_json::Value;

use crate::host::{HostArgs, Target, now_ms, parse_kv};

#[derive(Debug, Clone, Args)]
pub struct FlowArgs {
    #[command(subcommand)]
    pub command: FlowCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum FlowCmd {
    /// Print or write a starter composable workflow spec (YAML or JSON).
    Init(FlowInitArgs),
    /// Parse and validate a workflow spec (YAML or JSON) and display its plan tree.
    Validate(FlowValidateArgs),
    /// Execute a workflow locally or over SSH.
    Run(Box<FlowRunArgs>),
    /// Inspect a completed or in-progress flow run bundle (`flow-run.json`).
    Status(FlowStatusArgs),
}

#[derive(Debug, Clone, Args)]
pub struct FlowInitArgs {
    /// Starter template (`plan-decompose-swarm` or `parallel-review`).
    #[arg(default_value = "plan-decompose-swarm")]
    pub preset: String,
    /// Emit JSON instead of YAML.
    #[arg(long)]
    pub json: bool,
    /// Write the generated spec to a file instead of stdout.
    #[arg(short = 'o', long, value_name = "PATH")]
    pub out: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct FlowValidateArgs {
    /// Path to a workflow `.yaml`, `.yml`, or `.json` file (or `-` for stdin).
    pub spec: String,
    /// Print the normalized workflow spec as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct FlowRunArgs {
    /// Path to a workflow `.yaml`, `.yml`, or `.json` file (or `-` for stdin).
    pub spec: String,
    /// Working directory on the target host.
    #[arg(default_value = ".")]
    pub cwd: String,
    /// Workflow input as `key=value` (repeatable; valid JSON values are parsed as JSON).
    #[arg(short = 'i', long = "input", value_name = "KEY=VAL")]
    pub inputs: Vec<String>,
    /// Workflow input read from a file as `key=path` (repeatable).
    #[arg(long = "input-file", value_name = "KEY=PATH")]
    pub input_files: Vec<String>,
    /// Output directory for `flow-run.json` and optional wire recordings.
    #[arg(short = 'o', long, value_name = "DIR")]
    pub out: Option<String>,
    /// Optional run identifier slug.
    #[arg(long, value_name = "ID")]
    pub name: Option<String>,
    /// Auto-approve all `gate` checkpoints without prompting.
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Validate inputs and print the initial dispatched actions without executing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Record raw harness wire traffic for every agent step under `<out>/steps/<task_id>/`.
    #[arg(long)]
    pub record: bool,
    /// Keep detached ACC sessions on the host after each step finishes.
    #[arg(long)]
    pub keep_sessions: bool,
    /// Default timeout in seconds for steps without an explicit timeout.
    #[arg(long, default_value_t = 600)]
    pub timeout: u64,
    /// Emit NDJSON progress events and the final JSON report.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub host: HostArgs,
}

#[derive(Debug, Clone, Args)]
pub struct FlowStatusArgs {
    /// Directory containing `flow-run.json` (or direct path to `flow-run.json`).
    pub path: String,
    /// Emit raw JSON report.
    #[arg(long)]
    pub json: bool,
}

pub fn run(args: FlowArgs) -> Result<ExitCode, String> {
    match args.command {
        FlowCmd::Init(a) => cmd_init(a),
        FlowCmd::Validate(a) => cmd_validate(a),
        FlowCmd::Run(a) => cmd_run(*a),
        FlowCmd::Status(a) => cmd_status(a),
    }
}

fn cmd_init(args: FlowInitArgs) -> Result<ExitCode, String> {
    let wf = match args.preset.as_str() {
        "plan-decompose-swarm" | "swarm" => acc_flow::presets::plan_decompose_swarm(),
        "parallel-review" | "review" => acc_flow::presets::parallel_review_synthesize(),
        other => {
            return Err(format!(
                "unknown preset {other:?} (available: plan-decompose-swarm, parallel-review)"
            ));
        }
    };
    let rendered = if args.json {
        wf.to_json_pretty().map_err(|e| e.to_string())?
    } else {
        wf.to_yaml().map_err(|e| e.to_string())?
    };
    if let Some(path) = args.out {
        fs::write(&path, rendered).map_err(|e| format!("write {path}: {e}"))?;
        eprintln!("wrote workflow spec to {path}");
    } else {
        print!("{rendered}");
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_validate(args: FlowValidateArgs) -> Result<ExitCode, String> {
    let wf = load_workflow(&args.spec)?;
    wf.validate().map_err(|e| e.to_string())?;
    if args.json {
        let out = wf.to_json_pretty().map_err(|e| e.to_string())?;
        println!("{out}");
    } else {
        println!("workflow: {} (schema v{})", wf.name, wf.schema_version);
        if let Some(desc) = &wf.description {
            println!("  {desc}");
        }
        if !wf.inputs.is_empty() {
            println!("inputs:");
            for (name, spec) in &wf.inputs {
                let req = if spec.required { "required" } else { "optional" };
                let desc = spec.description.as_deref().unwrap_or("");
                println!("  - {name} ({req}) {desc}");
            }
        }
        println!("tree:");
        print_node_tree(&wf.root, 1);
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_run(args: FlowRunArgs) -> Result<ExitCode, String> {
    let wf = load_workflow(&args.spec)?;
    let inputs = parse_inputs(&args.inputs, &args.input_files)?;
    let run_id = make_run_id(args.name.as_deref(), &wf.name);
    let mut engine = FlowEngine::new(&run_id, wf, inputs).map_err(|e| e.to_string())?;

    if args.dry_run {
        let actions = engine.poll();
        if args.json {
            let pretty = serde_json::to_string_pretty(&actions).map_err(|e| e.to_string())?;
            println!("{pretty}");
        } else {
            println!(
                "dry-run: {} (run_id={run_id}) — {} initial action(s):",
                engine.workflow().name,
                actions.len()
            );
            for act in &actions {
                println!("  - [{}] {}", act.task_id(), act.instance_id());
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    let target = Target::connect(&args.host)?;
    let cwd = target.resolve_cwd(&args.cwd)?;
    let out_dir = match args.out {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(".acc-flow").join(&run_id),
    };

    let mut cfg = RunnerConfig::new(cwd);
    cfg.out_dir = Some(out_dir.clone());
    cfg.record_wire = args.record;
    cfg.keep_sessions = args.keep_sessions;
    cfg.default_timeout_secs = args.timeout;
    cfg.auto_approve_gates = args.yes;

    if !args.json {
        eprintln!(
            "acc flow: {} (run_id={run_id}, host={}, out={})",
            engine.workflow().name,
            args.host.display_dest(),
            out_dir.display()
        );
    }

    let json_mode = args.json;
    let report = target
        .block_on(FlowRunner::run(
            engine,
            target.host().clone(),
            cfg,
            |ev| {
                if json_mode {
                    if let Ok(line) = serde_json::to_string(&ev) {
                        println!("{line}");
                    }
                } else {
                    print_runner_event(&ev);
                }
            },
            prompt_gate,
        ))
        .map_err(|e| e.to_string())?;

    if args.json {
        let line = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        println!("{line}");
    } else {
        print_report_summary(&report, &out_dir);
    }

    Ok(if report.status == FlowStatus::Completed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn cmd_status(args: FlowStatusArgs) -> Result<ExitCode, String> {
    let p = PathBuf::from(&args.path);
    let file = if p.is_dir() { p.join("flow-run.json") } else { p };
    let raw = fs::read_to_string(&file).map_err(|e| format!("read {}: {e}", file.display()))?;
    let report: FlowRunReport =
        serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", file.display()))?;

    if args.json {
        let pretty = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        println!("{pretty}");
    } else {
        let dir = file.parent().unwrap_or_else(|| Path::new("."));
        print_report_summary(&report, dir);
    }
    Ok(ExitCode::SUCCESS)
}

fn load_workflow(path: &str) -> Result<Workflow, String> {
    let raw = if path == "-" {
        let mut buf = String::new();
        io::Read::read_to_string(&mut io::stdin(), &mut buf).map_err(|e| format!("read stdin: {e}"))?;
        buf
    } else {
        fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?
    };
    Workflow::from_str_auto(&raw).map_err(|e| e.to_string())
}

fn parse_inputs(pairs: &[String], file_pairs: &[String]) -> Result<BTreeMap<String, Value>, String> {
    let mut map = BTreeMap::new();
    for kv in pairs {
        let (k, v) = parse_kv(kv)?;
        let val = serde_json::from_str::<Value>(&v).unwrap_or(Value::String(v));
        map.insert(k, val);
    }
    for kv in file_pairs {
        let (k, path) = parse_kv(kv)?;
        let content = fs::read_to_string(&path).map_err(|e| format!("read input file {path}: {e}"))?;
        map.insert(k, Value::String(content));
    }
    Ok(map)
}

fn make_run_id(slug: Option<&str>, workflow_name: &str) -> String {
    let base = slug.unwrap_or(workflow_name);
    let clean: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let ts = now_ms() % 1_000_000_000;
    format!("{clean}-{ts:x}")
}

fn print_node_tree(node: &Node, depth: usize) {
    let indent = "  ".repeat(depth);
    match node {
        Node::Agent(s) => {
            let model = s.model.as_deref().map(|m| format!(":{m}")).unwrap_or_default();
            let out = if s.output == acc_flow::OutputFormat::Json {
                " -> json"
            } else {
                ""
            };
            println!(
                "{indent}- agent {} ({}{model}{out})",
                s.id,
                s.harness.display_name()
            );
        }
        Node::Shell(s) => {
            println!("{indent}- shell {}: {}", s.id, s.command);
        }
        Node::Worktree(s) => {
            let name = s
                .name
                .as_deref()
                .map(|n| format!(" name={n}"))
                .unwrap_or_default();
            println!("{indent}- worktree {}{name}", s.id);
            print_node_tree(&s.body, depth + 1);
        }
        Node::Retry(s) => {
            println!("{indent}- retry {} (max_retries={})", s.id, s.max_retries);
            print_node_tree(&s.body, depth + 1);
        }
        Node::Merge(s) => {
            println!(
                "{indent}- merge {} ({:?}, on_conflict={:?})",
                s.id, s.strategy, s.on_conflict
            );
            print_node_tree(&s.body, depth + 1);
        }
        Node::Gate(s) => {
            println!("{indent}- gate {}", s.id);
        }
        Node::Sequence(s) => {
            println!("{indent}- sequence {}", s.id);
            for child in &s.steps {
                print_node_tree(child, depth + 1);
            }
        }
        Node::Parallel(s) => {
            let conc = s
                .max_concurrency
                .map(|n| format!(" concurrency={n}"))
                .unwrap_or_default();
            println!("{indent}- parallel {}{conc}", s.id);
            for branch in &s.branches {
                print_node_tree(branch, depth + 1);
            }
        }
        Node::Map(s) => {
            let conc = s
                .max_concurrency
                .map(|n| format!(" concurrency={n}"))
                .unwrap_or_default();
            println!("{indent}- map {} over {}{conc}", s.id, s.items_from);
            print_node_tree(&s.body, depth + 1);
        }
    }
}

fn print_runner_event(ev: &RunnerEvent) {
    match ev {
        RunnerEvent::FlowStarted { .. } | RunnerEvent::StepSessionUpdate { .. } => {}
        RunnerEvent::ActionDispatched {
            instance_id,
            kind,
            detail,
            ..
        } => {
            eprintln!("  [start] {instance_id} ({kind}: {detail})");
        }
        RunnerEvent::TaskFinished {
            instance_id,
            ok,
            error,
            wall_ms,
            ..
        } => {
            let secs = *wall_ms as f64 / 1000.0;
            if *ok {
                eprintln!("  [done]  {instance_id} ({secs:.1}s)");
            } else {
                eprintln!(
                    "  [fail]  {instance_id} ({secs:.1}s): {}",
                    error.as_deref().unwrap_or("unknown error")
                );
            }
        }
        RunnerEvent::MergeWorktree {
            instance_id,
            branch,
            merged,
            error,
            ..
        } => {
            if *merged {
                eprintln!("  [merge] {instance_id} merged {branch}");
            } else {
                eprintln!(
                    "  [merge] {instance_id} conflict on {branch}: {}",
                    error.as_deref().unwrap_or("conflict")
                );
            }
        }
        RunnerEvent::FlowFinished { status, error, .. } => {
            if let Some(err) = error {
                eprintln!("acc flow: {status:?} — {err}");
            } else {
                eprintln!("acc flow: {status:?}");
            }
        }
    }
}

fn prompt_gate(gate: &GateTask) -> GateDecision {
    eprintln!("\n=== GATE: {} ===", gate.instance_id);
    eprintln!("{}", gate.prompt);
    eprint!("Approve? [y/N]: ");
    let _ = io::stderr().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return GateDecision {
            approved: false,
            feedback: Some("stdin closed at gate".to_owned()),
        };
    }
    let trimmed = line.trim();
    let approved = matches!(trimmed.to_ascii_lowercase().as_str(), "y" | "yes");
    GateDecision {
        approved,
        feedback: (!approved && !trimmed.is_empty()).then(|| trimmed.to_owned()),
    }
}

fn print_report_summary(report: &FlowRunReport, out_dir: &Path) {
    println!(
        "\nFlow {} ({}) — {:?} in {:.1}s",
        report.workflow_name,
        report.run_id,
        report.status,
        report.wall_ms as f64 / 1000.0
    );
    if report.total_input_tokens > 0 || report.total_output_tokens > 0 || report.total_cost_usd > 0.0 {
        println!(
            "Usage: in={} out={} cost=${:.4}",
            report.total_input_tokens, report.total_output_tokens, report.total_cost_usd
        );
    }
    println!("Steps:");
    for tr in &report.traces {
        let state = match &tr.status {
            NodeStatus::Pending => "pending",
            NodeStatus::Running => "running",
            NodeStatus::WaitingGate => "gate",
            NodeStatus::Merging => "merging",
            NodeStatus::Completed => "done",
            NodeStatus::Failed { .. } => "FAILED",
            NodeStatus::Skipped => "skipped",
        };
        let branch = tr
            .output
            .as_ref()
            .and_then(|o| o.worktree.as_ref())
            .map(|w| format!(" [{}]", w.branch))
            .unwrap_or_default();
        println!("  {:<8} {:<10} {}{branch}", state, tr.kind, tr.instance_id);
        if let NodeStatus::Failed { error } = &tr.status {
            println!("           error: {error}");
        }
    }
    println!("Bundle: {}", out_dir.join("flow-run.json").display());
}
