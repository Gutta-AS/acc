//! Driver construction, snapshot restoration, usage merging, and session id helpers.

use serde_json::Value;

use crate::acp::{AcpConfig, AcpDriver, Start};
use crate::claude::{ClaudeConfig, ClaudeDriver};
use crate::codex::{CodexConfig, CodexDriver};
use crate::driver::Driver;
use crate::event::{Approval, ApprovedBy, Usage};
use crate::harness::Harness;
use crate::pi::PiDriver;
use crate::transcript::{ItemChange, Transcript};

use super::types::{SessionSpec, Update};

/// The driver for `spec`, configured with everything it was launched with
/// (model, permission, persona, system prompt, MCP servers, denying instead
/// of prompting). With `attach` it adopts a process another client already
/// started from its traffic instead of opening a session. `tag` is this
/// client's request-id tag (`[A-Za-z0-9_-]`).
pub fn driver_for(spec: &SessionSpec, attach: bool, tag: &str) -> Box<dyn Driver> {
    let resume = if attach { None } else { spec.resume.clone() };
    match spec.harness {
        Harness::Claude => Box::new(ClaudeDriver::new(ClaudeConfig {
            model: spec.model.clone(),
            permission_mode: spec.permission.clone(),
            fork: spec.fork,
            client_tag: Some(tag.to_owned()),
            // Only the client that launches a fresh session asks, and not
            // when the embedder named it.
            auto_title: !attach && spec.resume.is_none() && spec.title.is_none(),
            deny_instead_of_prompting: spec.deny_instead_of_prompting,
        })),
        Harness::Codex => {
            let (approval_policy, permissions) = codex_permission_split(spec.permission.as_deref());
            Box::new(CodexDriver::new(CodexConfig {
                resume,
                // The process already runs in the session's directory.
                cwd: None,
                model: spec.model.clone(),
                approval_policy,
                permissions,
                developer_instructions: crate::progress::with_ask_for_plan(
                    spec.system_prompt.as_deref(),
                    spec.ask_for_plan,
                ),
                mcp_servers: spec.mcp_servers.clone(),
                client_tag: Some(tag.to_owned()),
            }))
        }
        Harness::Pi => Box::new(PiDriver::with_id_prefix(tag)),
        h @ (Harness::Cursor
        | Harness::Copilot
        | Harness::Opencode
        | Harness::Antigravity
        | Harness::Vibe) => {
            let start = match (attach, resume) {
                (true, _) => Start::Attach,
                (false, Some(session_id)) => Start::Resume { session_id },
                (false, None) => Start::New,
            };
            let mut cfg = AcpConfig::new(spec.cwd.clone(), start);
            cfg.client_tag = tag.to_owned();
            cfg.model = spec.model.clone();
            cfg.permission = spec.permission.clone();
            cfg.system_prompt = spec.system_prompt.clone();
            cfg.ask_for_plan = spec.ask_for_plan;
            cfg.mcp_servers = spec.mcp_servers.clone();
            cfg.agent = spec.agent.clone();
            Box::new(AcpDriver::new(h, cfg))
        }
    }
}

/// Splits a launch permission into Codex `approvalPolicy` vs profile id.
/// Profiles are `:read-only`, `:workspace`, `:danger-full-access` (and custom
/// ones). Approval policies are `untrusted`, `on-request`, `never`.
pub(super) fn codex_permission_split(permission: Option<&str>) -> (Option<String>, Option<String>) {
    match permission.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) if matches!(p, "untrusted" | "on-request" | "never") => (Some(p.to_owned()), None),
        Some(p) => (None, Some(p.to_owned())),
        None => (None, None),
    }
}

pub(super) fn restore_driver(harness: Harness, state: Value) -> Result<Box<dyn Driver>, serde_json::Error> {
    Ok(match harness {
        Harness::Claude => Box::new(serde_json::from_value::<ClaudeDriver>(state)?),
        Harness::Codex => Box::new(serde_json::from_value::<CodexDriver>(state)?),
        Harness::Pi => Box::new(serde_json::from_value::<PiDriver>(state)?),
        Harness::Cursor | Harness::Copilot | Harness::Opencode | Harness::Antigravity | Harness::Vibe => {
            Box::new(serde_json::from_value::<AcpDriver>(state)?)
        }
    })
}

/// Whether the harness takes a prompt before it reports its session.
pub(crate) fn prompt_before_session(h: Harness) -> bool {
    matches!(h, Harness::Claude | Harness::Pi)
}

/// What the harness's own review said about a request ACC's policy
/// answered, for the policy's notice: ` (escalated by the agent: <trigger>)`.
pub(super) fn escalation(review: Option<&Approval>) -> String {
    match review {
        Some(Approval {
            approved_by: ApprovedBy::User,
            trigger,
            ..
        }) => match trigger {
            Some(t) => format!(" (escalated by the agent: {t})"),
            None => " (escalated by the agent)".to_owned(),
        },
        _ => String::new(),
    }
}

/// Updates for items [`Transcript`] closed itself, as if the harness had
/// completed them.
pub fn completions(changes: Vec<ItemChange>, transcript: &Transcript, replay: bool) -> Vec<Update> {
    changes
        .into_iter()
        .map(|change| Update {
            event: transcript.completion(&change),
            item: Some(change),
            replay,
        })
        .collect()
}

pub(super) fn merge_usage(into: &mut Usage, from: &Usage) {
    macro_rules! take {
        ($($f:ident),*) => { $( if from.$f.is_some() { into.$f = from.$f; } )* };
    }
    take!(
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cost_usd,
        context_used,
        context_window
    );
    if from.other_cost.is_some() {
        into.other_cost.clone_from(&from.other_cost);
    }
}

/// Script printing the absolute path of `dir` (`~` expanded), or failing
/// when it isn't a directory. ACP harnesses need absolute paths.
pub fn resolve_dir_script(dir: &str) -> String {
    let path = match dir.strip_prefix("~/") {
        Some(rest) => format!("\"$HOME\"/{}", crate::shell::quote(rest)),
        None if dir == "~" || dir.is_empty() => "\"$HOME\"".to_owned(),
        None => crate::shell::quote(dir),
    };
    format!("cd {path} && pwd -P\n")
}

/// A new session id from caller-supplied randomness (the core has no RNG):
/// `<harness>-<base32 of entropy>`.
pub fn new_session_id(harness: Harness, entropy: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::from(harness.program());
    out.push('-');
    let mut bits = 0u32;
    let mut acc = 0u32;
    for &b in entropy.iter().take(15) {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((acc >> bits) & 31) as usize] as char);
        }
    }
    out
}
