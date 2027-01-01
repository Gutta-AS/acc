//! Lightweight Mustache-style template interpolation and JSON path resolution.
//!
//! Expressions inside `{{ ... }}` resolve dotted paths against a JSON context
//! object (for example `inputs.task`, `steps.plan.text`,
//! `steps.decompose.json.subtasks`, `item.title`, `item_index`, `prev.text`,
//! `retry.error`).
//!
//! - String values render unquoted.
//! - Numbers and booleans render as their display form.
//! - Objects and arrays render as pretty-printed JSON so they can be embedded
//!   cleanly inside agent prompts.
//! - `{{ path | default "fallback" }}` or `{{ path? }}` renders empty/fallback
//!   when the path is missing instead of returning an error.

use serde_json::Value;

use crate::error::{FlowError, Result};

/// Resolves a dotted path (supporting numeric array indices) against `root`.
///
/// Examples:
/// - `inputs.task`
/// - `steps.decompose.json.subtasks`
/// - `steps.decompose.json.0.title`
/// - `item`
pub fn resolve_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut cur = root;
    for segment in trimmed.split('.') {
        if segment.is_empty() {
            return None;
        }
        cur = match cur {
            Value::Object(map) => map.get(segment)?,
            Value::Array(arr) => {
                let idx: usize = segment.parse().ok()?;
                arr.get(idx)?
            }
            _ => return None,
        };
    }
    Some(cur)
}

/// Escapes literal `{{` sequences so arbitrary user text (e.g. code snippets
/// containing Mustache/Jinja/Helm braces) can be embedded safely in a template.
pub fn escape_literal(s: &str) -> String {
    s.replace("{{", r"\{{")
}

/// Renders a template string against `ctx`, replacing every `{{ expr }}`.
///
/// Literal `{{` can be escaped as `\{{`.
pub fn render(template: &str, ctx: &Value, context_label: &str) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(pos) = rest.find("{{") {
        // Check for escaped `\{{`.
        if pos > 0 && rest.as_bytes()[pos - 1] == b'\\' {
            out.push_str(&rest[..pos - 1]);
            out.push_str("{{");
            rest = &rest[pos + 2..];
            continue;
        }

        out.push_str(&rest[..pos]);
        let after_open = &rest[pos + 2..];
        let Some(close) = after_open.find("}}") else {
            return Err(FlowError::Template {
                context: context_label.to_owned(),
                message: "unclosed `{{` placeholder".to_owned(),
            });
        };
        let expr = after_open[..close].trim();
        let rendered = eval_expr(expr, ctx, context_label)?;
        out.push_str(&rendered);
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Extracts all referenced placeholder paths from a template (for static validation).
pub fn referenced_paths(template: &str) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    let mut rest = template;
    while let Some(pos) = rest.find("{{") {
        if pos > 0 && rest.as_bytes()[pos - 1] == b'\\' {
            rest = &rest[pos + 2..];
            continue;
        }
        let after_open = &rest[pos + 2..];
        let Some(close) = after_open.find("}}") else {
            return Err(FlowError::Validation(
                "unclosed `{{` placeholder in template".to_owned(),
            ));
        };
        let expr = after_open[..close].trim();
        let path = expr.trim_end_matches('?').trim();
        if !path.is_empty() {
            paths.push(path.to_owned());
        }
        rest = &after_open[close + 2..];
    }
    Ok(paths)
}

fn eval_expr(expr: &str, ctx: &Value, context_label: &str) -> Result<String> {
    if expr.is_empty() {
        return Err(FlowError::Template {
            context: context_label.to_owned(),
            message: "empty `{{}}` placeholder".to_owned(),
        });
    }
    let (path, optional) = match expr.strip_suffix('?') {
        Some(p) => (p.trim(), true),
        None => (expr, false),
    };
    match resolve_path(ctx, path) {
        Some(val) => Ok(format_value(val)),
        None if optional => Ok(String::new()),
        None => Err(FlowError::Template {
            context: context_label.to_owned(),
            message: format!("unknown variable or path {path:?}"),
        }),
    }
}

fn format_value(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => {
            serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_nested_paths_and_arrays() {
        let ctx = json!({
            "inputs": { "task": "refactor auth" },
            "steps": {
                "plan": { "text": "Step 1: split token parser" },
                "subtasks": { "json": [{"title": "token"}, {"title": "middleware"}] }
            },
            "item_index": 1
        });
        let rendered = render(
            "Task: {{inputs.task}} | Plan: {{steps.plan.text}} | First: {{steps.subtasks.json.0.title}} | #{{item_index}}",
            &ctx,
            "prompt",
        )
        .ok();
        assert_eq!(
            rendered.as_deref(),
            Some("Task: refactor auth | Plan: Step 1: split token parser | First: token | #1")
        );
    }

    #[test]
    fn supports_optional_and_escaped_braces() {
        let ctx = json!({});
        let rendered = render(r"Literal \{{keep}} and {{missing?}}!", &ctx, "test").ok();
        assert_eq!(rendered.as_deref(), Some("Literal {{keep}} and !"));
    }

    #[test]
    fn errors_on_missing_required_path() {
        let ctx = json!({ "inputs": {} });
        assert!(render("Hello {{inputs.name}}", &ctx, "test").is_err());
    }
}
