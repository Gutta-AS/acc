//! Sans-IO composable workflow engine (`acc_flow`) exposed to Swift and Kotlin via UniFFI.
//!
//! Workflows, actions, task results, node traces, and snapshots cross the FFI
//! boundary as canonical JSON matching `acc-flow`'s serde shapes (identical to
//! `acc-wasm` and `@acc/node`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use acc_flow::{FlowEngine, FlowError, FlowSnapshot, TaskResult, Workflow};
use serde_json::Value;

use crate::AccError;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn flow_err(e: FlowError) -> AccError {
    AccError::InvalidArgument {
        reason: e.to_string(),
    }
}

fn parse_json<T: for<'de> serde::Deserialize<'de>>(json: &str, what: &str) -> Result<T, AccError> {
    serde_json::from_str(json).map_err(|e| AccError::InvalidArgument {
        reason: format!("invalid {what}: {e}"),
    })
}

fn to_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

/// Parses a YAML or JSON workflow string, validates it, and returns the
/// canonical `Workflow` JSON string.
#[uniffi::export]
pub fn parse_workflow(spec: String) -> Result<String, AccError> {
    let wf = Workflow::from_str_auto(&spec).map_err(flow_err)?;
    wf.validate().map_err(flow_err)?;
    Ok(to_json(&wf))
}

/// Validates a `Workflow` JSON string.
#[uniffi::export]
pub fn validate_workflow(workflow_json: String) -> Result<(), AccError> {
    let wf: Workflow = parse_json(&workflow_json, "workflow")?;
    wf.validate().map_err(flow_err)
}

/// Serializes a `Workflow` JSON string to YAML.
#[uniffi::export]
pub fn workflow_to_yaml(workflow_json: String) -> Result<String, AccError> {
    let wf: Workflow = parse_json(&workflow_json, "workflow")?;
    wf.validate().map_err(flow_err)?;
    wf.to_yaml().map_err(flow_err)
}

/// Sans-IO composable workflow state machine for driving workflows,
/// interactive gates, and snapshot/resume from Swift and Kotlin.
#[derive(Debug, uniffi::Object)]
pub struct AccFlowEngine {
    inner: Mutex<FlowEngine>,
}

#[uniffi::export]
impl AccFlowEngine {
    /// Creates a new workflow engine from `workflow_json`, optional JSON object
    /// `inputs_json`, and optional JSON map `trace_context_json`.
    #[uniffi::constructor]
    pub fn new(
        run_id: String,
        workflow_json: String,
        inputs_json: Option<String>,
        trace_context_json: Option<String>,
    ) -> Result<Arc<Self>, AccError> {
        let wf: Workflow = parse_json(&workflow_json, "workflow")?;
        let inputs: BTreeMap<String, Value> = match inputs_json {
            Some(s) if !s.trim().is_empty() => parse_json(&s, "workflow inputs")?,
            _ => BTreeMap::new(),
        };
        let mut engine = FlowEngine::new(run_id, wf, inputs).map_err(flow_err)?;
        if let Some(s) = trace_context_json
            && !s.trim().is_empty()
        {
            let ctx: BTreeMap<String, String> = parse_json(&s, "trace context")?;
            engine = engine.with_trace_context(ctx);
        }
        Ok(Arc::new(Self {
            inner: Mutex::new(engine),
        }))
    }

    /// Restores a previously snapshotted `AccFlowEngine`.
    #[uniffi::constructor]
    pub fn restore(snapshot_json: String) -> Result<Arc<Self>, AccError> {
        let snap: FlowSnapshot = parse_json(&snapshot_json, "flow snapshot")?;
        let engine = FlowEngine::restore(snap).map_err(flow_err)?;
        Ok(Arc::new(Self {
            inner: Mutex::new(engine),
        }))
    }

    pub fn run_id(&self) -> String {
        lock(&self.inner).run_id().to_owned()
    }

    /// Current `FlowStatus` serialized as JSON (`"running"`, `"waiting_for_gate"`,
    /// `"completed"`, `"failed"`).
    pub fn status(&self) -> String {
        to_json(&lock(&self.inner).status())
    }

    pub fn is_finished(&self) -> bool {
        lock(&self.inner).is_finished()
    }

    /// Final root `NodeOutput` serialized as JSON, if completed.
    pub fn output(&self) -> Option<String> {
        lock(&self.inner).output().map(to_json)
    }

    pub fn error(&self) -> Option<String> {
        lock(&self.inner).error().map(str::to_owned)
    }

    /// Flattened depth-first `NodeTrace[]` serialized as JSON.
    pub fn traces(&self) -> String {
        to_json(&lock(&self.inner).traces())
    }

    /// Attached `trace_context` map serialized as JSON.
    pub fn trace_context(&self) -> String {
        to_json(lock(&self.inner).trace_context())
    }

    /// Portable `FlowSnapshot` serialized as JSON.
    pub fn snapshot(&self) -> String {
        to_json(&lock(&self.inner).snapshot())
    }

    /// Advances the state machine and returns ready `Action[]` as JSON.
    /// Pass `now_ms` to stamp `started_at_ms` / `finished_at_ms` on traces.
    pub fn poll(&self, now_ms: Option<u64>) -> String {
        let mut engine = lock(&self.inner);
        let actions = match now_ms {
            Some(ts) => engine.poll_at(ts),
            None => engine.poll(),
        };
        to_json(&actions)
    }

    /// Delivers a `TaskResult` JSON payload back to the state machine.
    pub fn complete(&self, result_json: String, now_ms: Option<u64>) -> Result<(), AccError> {
        let result: TaskResult = parse_json(&result_json, "task result")?;
        let mut engine = lock(&self.inner);
        match now_ms {
            Some(ts) => engine.complete_at(result, ts),
            None => engine.complete(result),
        }
        .map_err(flow_err)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_drives_and_restores_workflow_through_ffi() {
        let yaml = r#"
name: ffi-demo
root:
  kind: sequence
  id: pipe
  steps:
    - kind: agent
      id: plan
      harness: claude
      prompt: "Plan {{inputs.topic}}"
    - kind: shell
      id: verify
      command: "echo {{steps.plan.text}}"
"#;
        let wf_json = parse_workflow(yaml.into()).unwrap();
        validate_workflow(wf_json.clone()).unwrap();
        assert!(workflow_to_yaml(wf_json.clone()).unwrap().contains("ffi-demo"));

        let engine = AccFlowEngine::new(
            "ffi-run-1".into(),
            wf_json,
            Some(r#"{"topic":"oauth"}"#.into()),
            Some(r#"{"traceparent":"00-1234-5678-01"}"#.into()),
        )
        .unwrap();
        assert_eq!(engine.run_id(), "ffi-run-1");

        let actions: Vec<Value> = serde_json::from_str(&engine.poll(Some(1000))).unwrap();
        assert_eq!(actions.len(), 1);
        let task_id = actions[0]["task_id"].as_str().unwrap();
        assert_eq!(actions[0]["labels"]["traceparent"], "00-1234-5678-01");

        let restored = AccFlowEngine::restore(engine.snapshot()).unwrap();
        let res1 = serde_json::json!({
            "task_id": task_id,
            "outcome": { "outcome": "agent_completed", "text": "plan-ok" }
        });
        restored.complete(res1.to_string(), Some(1200)).unwrap();

        let actions2: Vec<Value> = serde_json::from_str(&restored.poll(Some(1250))).unwrap();
        let res2 = serde_json::json!({
            "task_id": actions2[0]["task_id"],
            "outcome": { "outcome": "shell_completed", "stdout": "plan-ok", "stderr": "", "exit_code": 0 }
        });
        restored.complete(res2.to_string(), Some(1300)).unwrap();
        assert_eq!(restored.poll(Some(1300)), "[]");
        assert!(restored.is_finished());
        assert_eq!(restored.status(), "\"completed\"");
        assert!(restored.traces().contains("\"started_at_ms\":1000"));
    }
}
