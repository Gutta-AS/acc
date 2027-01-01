//! Error types for `acc-flow`.

use thiserror::Error;

/// Errors produced when parsing, validating, rendering, or driving a workflow.
#[derive(Debug, Error)]
pub enum FlowError {
    /// Failed to parse a workflow specification from JSON or YAML.
    #[error("parse workflow spec: {0}")]
    Parse(String),

    /// Workflow specification failed static validation.
    #[error("invalid workflow: {0}")]
    Validation(String),

    /// A required workflow input was not provided.
    #[error("missing required input {name:?}")]
    MissingInput { name: String },

    /// Template interpolation referenced an unknown variable or invalid path.
    #[error("template error in {context}: {message}")]
    Template { context: String, message: String },

    /// An agent or shell step declared `OutputFormat::Json`, but no valid JSON
    /// could be extracted from its output.
    #[error("step {step_id:?} expected JSON output: {message}")]
    InvalidJsonOutput { step_id: String, message: String },

    /// A `Map` node's `items_from` expression did not resolve to a JSON array.
    #[error("map node {node_id:?} expression {expr:?} did not resolve to a JSON array: {reason}")]
    InvalidMapItems {
        node_id: String,
        expr: String,
        reason: String,
    },

    /// Attempted to complete a task id that is not currently in flight.
    #[error("unknown or inactive task id {0:?}")]
    UnknownTask(String),

    /// Snapshot deserialization or version mismatch.
    #[error("invalid workflow snapshot: {0}")]
    Snapshot(String),

    /// Runner / host execution failure (enabled with the `runner` feature).
    #[error("execution error: {0}")]
    Execution(String),
}

pub type Result<T, E = FlowError> = std::result::Result<T, E>;
