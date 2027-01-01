//! `acc usage`: roll up token, cost, and quota usage across sessions.

use std::process::ExitCode;

use acc_core::usage::{self, UsageRecord};
use clap::Args;

use crate::host::{HostArgs, Target};
use crate::sessions::replay_session;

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
