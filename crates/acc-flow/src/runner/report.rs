//! Portable `flow-run.json` report building and atomic persistence.

use std::fs;
use std::path::Path;
use std::time::Instant;

use crate::engine::FlowEngine;
use crate::error::{FlowError, Result};

use super::{FlowRunReport, RunnerConfig, elapsed_ms, now_ms};

pub(super) fn build_report(
    engine: &FlowEngine,
    config: &RunnerConfig,
    started_at_ms: u64,
    started: Instant,
) -> FlowRunReport {
    let finished_at_ms = now_ms();
    let traces = engine.traces();
    let mut total_cost_usd = 0.0_f64;
    let mut total_input_tokens = 0_u64;
    let mut total_output_tokens = 0_u64;
    for tr in &traces {
        if let Some(u) = tr.output.as_ref().and_then(|o| o.usage.as_ref()) {
            if let Some(c) = u.cost_usd {
                total_cost_usd += c;
            }
            if let Some(i) = u.input_tokens {
                total_input_tokens = total_input_tokens.saturating_add(i);
            }
            if let Some(o) = u.output_tokens {
                total_output_tokens = total_output_tokens.saturating_add(o);
            }
        }
    }
    FlowRunReport {
        run_id: engine.run_id().to_owned(),
        workflow_name: engine.workflow().name.clone(),
        cwd: config.cwd.clone(),
        status: engine.status(),
        error: engine.error().map(str::to_owned),
        started_at_ms,
        finished_at_ms,
        wall_ms: elapsed_ms(started),
        trace_context: engine.trace_context().clone(),
        total_cost_usd,
        total_input_tokens,
        total_output_tokens,
        output: engine.output().cloned(),
        traces,
        snapshot: engine.snapshot(),
    }
}

pub(super) fn persist_report(
    engine: &FlowEngine,
    config: &RunnerConfig,
    started_at_ms: u64,
    started: Instant,
) {
    if config.write_report
        && let Some(dir) = &config.out_dir
    {
        let report = build_report(engine, config, started_at_ms, started);
        let _ = write_report(dir, &report);
    }
}

pub(super) fn write_report(dir: &Path, report: &FlowRunReport) -> Result<()> {
    let json = serde_json::to_string_pretty(report)
        .map_err(|e| FlowError::Execution(format!("serialize flow-run.json: {e}")))?;
    let tmp = dir.join("flow-run.json.tmp");
    let dst = dir.join("flow-run.json");
    fs::write(&tmp, json).map_err(|e| FlowError::Execution(format!("write {}: {e}", tmp.display())))?;
    fs::rename(&tmp, &dst).map_err(|e| FlowError::Execution(format!("rename {}: {e}", dst.display())))?;
    Ok(())
}
