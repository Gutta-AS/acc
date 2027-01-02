//! Sans-IO composable workflow engine (`acc_flow`) for browsers and Node via wasm-bindgen.
//!
//! Exports the exact same [`AccFlowEngine`] and workflow helper surface as
//! `acc-ffi` (enforced by `tests/parity.rs`), returning and accepting plain JS
//! objects shaped like `acc-flow`'s serde types.

use std::collections::BTreeMap;

use acc_flow::{FlowEngine, FlowError, FlowSnapshot, TaskResult, Workflow};
use serde_json::Value;
use wasm_bindgen::prelude::*;

use crate::{arg, error, js, ms};

fn flow_err(e: FlowError) -> JsValue {
    error("InvalidArgument", &e.to_string())
}

/// Parses a YAML or JSON workflow string, validates it, and returns the
/// canonical `Workflow` object.
#[wasm_bindgen(js_name = parseWorkflow)]
pub fn parse_workflow(spec: &str) -> Result<JsValue, JsValue> {
    let wf = Workflow::from_str_auto(spec).map_err(flow_err)?;
    wf.validate().map_err(flow_err)?;
    Ok(js(&wf))
}

/// Validates a JS/TS-constructed `Workflow` object.
#[wasm_bindgen(js_name = validateWorkflow)]
pub fn validate_workflow(workflow: JsValue) -> Result<(), JsValue> {
    let wf: Workflow = arg(workflow, "workflow")?;
    wf.validate().map_err(flow_err)
}

/// Serializes any JS/TS-constructed `Workflow` object to YAML.
#[wasm_bindgen(js_name = workflowToYaml)]
pub fn workflow_to_yaml(workflow: JsValue) -> Result<String, JsValue> {
    let wf: Workflow = arg(workflow, "workflow")?;
    wf.validate().map_err(flow_err)?;
    wf.to_yaml().map_err(flow_err)
}

/// Sans-IO composable workflow state machine for driving workflows,
/// interactive gates, and snapshot/resume in browsers and Node.
#[wasm_bindgen]
#[derive(Debug)]
pub struct AccFlowEngine {
    inner: FlowEngine,
}

#[wasm_bindgen]
impl AccFlowEngine {
    /// Creates a new workflow engine from a `Workflow` object, optional inputs
    /// object, and optional `traceContext` string map.
    #[wasm_bindgen(constructor)]
    pub fn new(
        run_id: String,
        workflow: JsValue,
        inputs: JsValue,
        trace_context: JsValue,
    ) -> Result<AccFlowEngine, JsValue> {
        let wf: Workflow = arg(workflow, "workflow")?;
        let inputs_map: BTreeMap<String, Value> = if inputs.is_null() || inputs.is_undefined() {
            BTreeMap::new()
        } else {
            arg(inputs, "workflow inputs")?
        };
        let mut engine = FlowEngine::new(run_id, wf, inputs_map).map_err(flow_err)?;
        if !trace_context.is_null() && !trace_context.is_undefined() {
            let ctx: BTreeMap<String, String> = arg(trace_context, "trace context")?;
            engine = engine.with_trace_context(ctx);
        }
        Ok(Self { inner: engine })
    }

    /// Restores a previously snapshotted `AccFlowEngine`.
    pub fn restore(snapshot: JsValue) -> Result<AccFlowEngine, JsValue> {
        let snap: FlowSnapshot = arg(snapshot, "flow snapshot")?;
        let engine = FlowEngine::restore(snap).map_err(flow_err)?;
        Ok(Self { inner: engine })
    }

    #[wasm_bindgen(getter, js_name = runId)]
    pub fn run_id(&self) -> String {
        self.inner.run_id().to_owned()
    }

    pub fn status(&self) -> JsValue {
        js(&self.inner.status())
    }

    #[wasm_bindgen(js_name = isFinished)]
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    pub fn output(&self) -> JsValue {
        js(&self.inner.output())
    }

    pub fn error(&self) -> Option<String> {
        self.inner.error().map(str::to_owned)
    }

    pub fn traces(&self) -> JsValue {
        js(&self.inner.traces())
    }

    #[wasm_bindgen(js_name = traceContext)]
    pub fn trace_context(&self) -> JsValue {
        js(self.inner.trace_context())
    }

    pub fn snapshot(&self) -> JsValue {
        js(&self.inner.snapshot())
    }

    /// Advances the state machine and returns ready `Action[]`.
    /// Pass `nowMs` to stamp `started_at_ms` / `finished_at_ms` on traces.
    pub fn poll(&mut self, now_ms: Option<f64>) -> JsValue {
        let actions = match now_ms {
            Some(v) => self.inner.poll_at(ms(v)),
            None => self.inner.poll(),
        };
        js(&actions)
    }

    /// Delivers a `TaskResult` back to the state machine.
    pub fn complete(&mut self, result: JsValue, now_ms: Option<f64>) -> Result<(), JsValue> {
        let res: TaskResult = arg(result, "task result")?;
        match now_ms {
            Some(v) => self.inner.complete_at(res, ms(v)),
            None => self.inner.complete(res),
        }
        .map_err(flow_err)
    }
}
