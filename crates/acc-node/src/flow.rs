//! `acc-flow` bindings for Node: sans-IO [`FlowEngine`], workflow parsing /
//! validation / YAML export, and `SshHost.runFlow` async execution.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use acc_flow::runner::{FlowRunner, GateDecision, RunnerConfig};
use acc_flow::{FlowEngine as CoreFlowEngine, FlowError, FlowSnapshot, TaskResult, Workflow};
use acc_ssh::Host;
use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde::Deserialize;
use serde_json::Value;

use crate::{fail, from_js, invalid, to_js};

fn flow_err(e: FlowError) -> Error {
    match e {
        FlowError::Validation(_)
        | FlowError::MissingInput { .. }
        | FlowError::UnknownTask(_)
        | FlowError::Snapshot(_)
        | FlowError::Template { .. } => invalid(e),
        other => fail("Driver", other),
    }
}

/// Parses a YAML or JSON workflow string, validates it, and returns the
/// canonical `Workflow` object.
#[napi(ts_return_type = "Workflow")]
pub fn parse_workflow(spec: String) -> Result<Value> {
    let wf = Workflow::from_str_auto(&spec).map_err(flow_err)?;
    wf.validate().map_err(flow_err)?;
    to_js(&wf)
}

/// Validates a JS/TS-constructed `Workflow` object.
#[napi(ts_args_type = "workflow: Workflow")]
pub fn validate_workflow(workflow: Value) -> Result<()> {
    let wf: Workflow = from_js(workflow, "workflow")?;
    wf.validate().map_err(flow_err)
}

/// Serializes any JS/TS-constructed `Workflow` object to YAML.
#[napi(ts_args_type = "workflow: Workflow")]
pub fn workflow_to_yaml(workflow: Value) -> Result<String> {
    let wf: Workflow = from_js(workflow, "workflow")?;
    wf.validate().map_err(flow_err)?;
    wf.to_yaml().map_err(flow_err)
}

/// Sans-IO composable workflow state machine for driving custom executors,
/// dry-runs, interactive gates, or snapshot/resume directly from Node/TypeScript.
#[napi]
pub struct FlowEngine {
    inner: CoreFlowEngine,
}

#[napi]
impl FlowEngine {
    #[napi(
        constructor,
        ts_args_type = "runId: string, workflow: Workflow, inputs?: Record<string, unknown> | null, traceContext?: Record<string, string> | null"
    )]
    pub fn new(
        run_id: String,
        workflow: Value,
        inputs: Option<Value>,
        trace_context: Option<Value>,
    ) -> Result<Self> {
        let wf: Workflow = from_js(workflow, "workflow")?;
        let inputs_map: BTreeMap<String, Value> = match inputs {
            Some(v) if !v.is_null() => from_js(v, "workflow inputs")?,
            _ => BTreeMap::new(),
        };
        let mut engine = CoreFlowEngine::new(run_id, wf, inputs_map).map_err(flow_err)?;
        if let Some(ctx_val) = trace_context
            && !ctx_val.is_null()
        {
            let ctx: BTreeMap<String, String> = from_js(ctx_val, "traceContext")?;
            engine = engine.with_trace_context(ctx);
        }
        Ok(Self { inner: engine })
    }

    /// Restores a previously snapshotted `FlowEngine`.
    #[napi(factory, ts_args_type = "snapshot: FlowSnapshot")]
    pub fn restore(snapshot: Value) -> Result<Self> {
        let snap: FlowSnapshot = from_js(snapshot, "flow snapshot")?;
        let inner = CoreFlowEngine::restore(snap).map_err(flow_err)?;
        Ok(Self { inner })
    }

    #[napi(getter)]
    pub fn run_id(&self) -> String {
        self.inner.run_id().to_owned()
    }

    #[napi(ts_return_type = "FlowStatus")]
    pub fn status(&self) -> Result<Value> {
        to_js(&self.inner.status())
    }

    #[napi]
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    #[napi(ts_return_type = "NodeOutput | null")]
    pub fn output(&self) -> Result<Value> {
        to_js(&self.inner.output())
    }

    #[napi]
    pub fn error(&self) -> Option<String> {
        self.inner.error().map(str::to_owned)
    }

    #[napi(ts_return_type = "NodeTrace[]")]
    pub fn traces(&self) -> Result<Value> {
        to_js(&self.inner.traces())
    }

    #[napi(ts_return_type = "Record<string, string>")]
    pub fn trace_context(&self) -> Result<Value> {
        to_js(self.inner.trace_context())
    }

    #[napi(ts_return_type = "FlowSnapshot")]
    pub fn snapshot(&self) -> Result<Value> {
        to_js(&self.inner.snapshot())
    }

    /// Advances the state machine and returns all newly ready `FlowAction`s.
    /// Pass `nowMs` to stamp `started_at_ms` / `finished_at_ms` on node traces.
    #[napi(ts_return_type = "FlowAction[]")]
    pub fn poll(&mut self, now_ms: Option<f64>) -> Result<Value> {
        let actions = match now_ms {
            Some(ms) if ms.is_finite() && ms >= 0.0 => self.inner.poll_at(ms as u64),
            _ => self.inner.poll(),
        };
        to_js(&actions)
    }

    /// Delivers the outcome of an in-flight action back to the state machine.
    #[napi(ts_args_type = "result: TaskResult, nowMs?: number | null")]
    pub fn complete(&mut self, result: Value, now_ms: Option<f64>) -> Result<()> {
        let res: TaskResult = from_js(result, "task result")?;
        match now_ms {
            Some(ms) if ms.is_finite() && ms >= 0.0 => self.inner.complete_at(res, ms as u64),
            _ => self.inner.complete(res),
        }
        .map_err(flow_err)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunFlowOptionsJs {
    cwd: String,
    #[serde(default)]
    inputs: BTreeMap<String, Value>,
    #[serde(default)]
    trace_context: BTreeMap<String, String>,
    #[serde(default)]
    out_dir: Option<String>,
    #[serde(default)]
    write_report: Option<bool>,
    #[serde(default)]
    record_wire: Option<bool>,
    #[serde(default)]
    keep_sessions: Option<bool>,
    #[serde(default)]
    default_timeout_secs: Option<u64>,
    #[serde(default)]
    auto_approve_gates: Option<bool>,
    #[serde(default)]
    gate_decisions: BTreeMap<String, GateDecision>,
    #[serde(default)]
    emit_step_events: Option<bool>,
    #[serde(default)]
    emit_step_deltas: Option<bool>,
}

pub(crate) async fn run_flow_on_host(
    host: Arc<Host>,
    run_id: String,
    workflow: Value,
    options: Value,
    on_event: Option<ThreadsafeFunction<Value, (), Value, napi::Status, false>>,
) -> Result<Value> {
    let wf: Workflow = from_js(workflow, "workflow")?;
    let opts: RunFlowOptionsJs = from_js(options, "runFlow options")?;
    let mut engine = CoreFlowEngine::new(run_id, wf, opts.inputs).map_err(flow_err)?;
    if !opts.trace_context.is_empty() {
        engine = engine.with_trace_context(opts.trace_context);
    }

    let mut cfg = RunnerConfig::new(opts.cwd);
    cfg.out_dir = opts.out_dir.map(PathBuf::from);
    cfg.write_report = opts.write_report.unwrap_or(cfg.out_dir.is_some());
    cfg.record_wire = opts.record_wire.unwrap_or(false);
    cfg.keep_sessions = opts.keep_sessions.unwrap_or(false);
    if let Some(secs) = opts.default_timeout_secs {
        cfg.default_timeout_secs = secs;
    }
    cfg.auto_approve_gates = opts.auto_approve_gates.unwrap_or(opts.gate_decisions.is_empty());
    if let Some(v) = opts.emit_step_events {
        cfg.emit_step_events = v;
    }
    if let Some(v) = opts.emit_step_deltas {
        cfg.emit_step_deltas = v;
    }

    let gate_decisions = opts.gate_decisions;
    let report = FlowRunner::run(
        engine,
        host,
        cfg,
        move |ev| {
            if let Some(cb) = &on_event
                && let Ok(val) = serde_json::to_value(&ev)
            {
                let _ = cb.call(val, ThreadsafeFunctionCallMode::NonBlocking);
            }
        },
        move |gate| {
            gate_decisions
                .get(&gate.instance_id)
                .or_else(|| gate_decisions.get(&gate.step_id))
                .cloned()
                .unwrap_or(GateDecision {
                    approved: false,
                    feedback: Some(format!("no gate decision provided for {}", gate.step_id)),
                })
        },
    )
    .await
    .map_err(flow_err)?;

    to_js(&report)
}
