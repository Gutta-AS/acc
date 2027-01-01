//! Structured JSON extraction from agent or shell text output.
//!
//! Models frequently wrap JSON in markdown fences (` ```json ... ``` `) or add
//! brief prose around it. [`extract_json`] handles raw JSON first, then fenced
//! blocks, then balanced `{...}` / `[...]` scanning.

use serde_json::Value;

/// Extracts a JSON [`Value`] from raw text output.
///
/// Resolution order:
/// 1. The entire trimmed string parses as JSON.
/// 2. The last fenced markdown code block (` ```json ` or ` ``` `) parses as JSON.
/// 3. The outermost balanced `{ ... }` or `[ ... ]` slice parses as JSON.
pub fn extract_json(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("output was empty".to_owned());
    }

    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return Ok(val);
    }

    // Check fenced code blocks (prefer the last valid block, since agents often
    // show examples before emitting their final structured answer).
    let mut fence_candidates = Vec::new();
    let mut rest = trimmed;
    while let Some(start) = rest.find("```") {
        let after_open = &rest[start + 3..];
        let Some(nl) = after_open.find('\n') else {
            break;
        };
        let lang = after_open[..nl].trim().to_ascii_lowercase();
        let body_start = &after_open[nl + 1..];
        let Some(end) = body_start.find("```") else {
            break;
        };
        let body = body_start[..end].trim();
        if (lang.is_empty() || lang == "json" || lang == "jsonc") && !body.is_empty() {
            fence_candidates.push(body);
        }
        rest = &body_start[end + 3..];
    }
    for candidate in fence_candidates.into_iter().rev() {
        if let Ok(val) = serde_json::from_str::<Value>(candidate) {
            return Ok(val);
        }
    }

    // Fallback: scan for balanced JSON objects or arrays.
    for (idx, ch) in trimmed.char_indices() {
        if ch != '{' && ch != '[' {
            continue;
        }
        if let Some(slice) = balanced_json_slice(&trimmed[idx..])
            && let Ok(val) = serde_json::from_str::<Value>(slice)
        {
            return Ok(val);
        }
    }

    Err("no valid JSON object or array found in output".to_owned())
}

/// Finds the prefix of `s` (starting at `{` or `[`) that forms a balanced JSON
/// container, respecting quoted strings and escapes.
fn balanced_json_slice(s: &str) -> Option<&str> {
    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in s.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => stack.push('}'),
            '[' => stack.push(']'),
            '}' | ']' => {
                let expected = stack.pop()?;
                if ch != expected {
                    return None;
                }
                if stack.is_empty() {
                    return Some(&s[..idx + ch.len_utf8()]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_raw_json() {
        let v = extract_json(r#"{"subtasks": [{"id": "a"}]}"#).ok();
        assert_eq!(v, Some(json!({"subtasks": [{"id": "a"}]})));
    }

    #[test]
    fn parses_fenced_json_preferring_last_block() {
        let text = "Here is an example:\n```json\n{\"example\": 1}\n```\n\nFinal output:\n```json\n[{\"title\": \"fix auth\"}, {\"title\": \"add tests\"}]\n```";
        let v = extract_json(text).ok();
        assert_eq!(v, Some(json!([{"title": "fix auth"}, {"title": "add tests"}])));
    }

    #[test]
    fn parses_balanced_json_with_prose_and_braces_in_strings() {
        let text = r#"Sure! Here is the plan: {"task": "handle } brace", "items": [1, 2]} Hope that helps!"#;
        let v = extract_json(text).ok();
        assert_eq!(v, Some(json!({"task": "handle } brace", "items": [1, 2]})));
    }

    #[test]
    fn rejects_non_json_text() {
        assert!(extract_json("just plain text without json").is_err());
        assert!(extract_json("   ").is_err());
    }
}
