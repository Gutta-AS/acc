//! Portable `race.json` manifest types, persistence, blind-redaction, selector
//! resolution, and status table rendering.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use acc_core::event::Usage;
use acc_core::policy::Policy;
use acc_core::sandbox::Sandbox;
use acc_core::session::SpendCap;
use serde::{Deserialize, Serialize};

pub(super) const RACE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    Queued,
    Running,
    Done,
    Failed,
    TimedOut,
    AuthRequired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyResult {
    pub exit_code: Option<i32>,
    pub passed: bool,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout_path: String,
    pub stderr_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaceCandidate {
    pub id: String,
    pub label: String,
    pub blind_slot: usize,
    pub blind_label: String,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launcher_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,

    pub status: CandidateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub wall_clock_ms: u64,
    pub turns: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    pub diff_files: usize,
    pub diff_added: usize,
    pub diff_removed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifyResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub record_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PickedRecord {
    pub candidate_id: String,
    pub blind_label: String,
    pub merged: bool,
    pub squash: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub picked_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaceManifest {
    pub schema_version: u32,
    pub race_id: String,
    pub created_at_ms: u64,
    pub cwd: String,
    pub host_dest: String,
    pub blind: bool,
    pub revealed: bool,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attach_images: Vec<String>,
    #[serde(default)]
    pub ask_for_plan: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_cmd: Option<String>,
    pub verify_timeout_sec: u64,
    pub timeout_sec: u64,
    pub concurrency: usize,
    pub use_worktree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_base: Option<String>,
    #[serde(default)]
    pub worktree_fetch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
    #[serde(default)]
    pub require_sandbox: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<Policy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_cap: Option<SpendCap>,
    #[serde(default)]
    pub keep_sessions: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    pub candidates: Vec<RaceCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked: Option<PickedRecord>,
}

pub(super) fn write_manifest(out_dir: &Path, manifest: &RaceManifest) -> Result<(), String> {
    let path = out_dir.join("race.json");
    let tmp = out_dir.join("race.json.tmp");
    let json = serde_json::to_string_pretty(manifest).map_err(|e| format!("serialize race.json: {e}"))?;
    fs::write(&tmp, json).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, &path).map_err(|e| format!("rename {}: {e}", path.display()))
}

pub(super) fn read_manifest(out_dir: &Path) -> Result<RaceManifest, String> {
    let path = out_dir.join("race.json");
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
}

pub(super) fn resolve_candidate_selector(manifest: &RaceManifest, selector: &str) -> Result<usize, String> {
    let q = selector.trim();
    if let Some(i) = manifest
        .candidates
        .iter()
        .position(|c| c.id.eq_ignore_ascii_case(q))
    {
        return Ok(i);
    }
    if let Some(i) = manifest
        .candidates
        .iter()
        .position(|c| c.blind_label.eq_ignore_ascii_case(q))
    {
        return Ok(i);
    }
    if q.len() == 1 {
        let ch = q.as_bytes()[0].to_ascii_uppercase();
        if ch.is_ascii_uppercase() {
            let slot = usize::from(ch - b'A');
            if let Some(i) = manifest.candidates.iter().position(|c| c.blind_slot == slot) {
                return Ok(i);
            }
        }
    }
    if let Ok(num) = q.parse::<usize>()
        && num >= 1
    {
        let slot = num - 1;
        if let Some(i) = manifest.candidates.iter().position(|c| c.blind_slot == slot) {
            return Ok(i);
        }
    }
    Err(format!(
        "candidate {selector:?} not found (use blind slot A..Z, 1..N, or candidate id)"
    ))
}

/// Produces a JSON view of `manifest` with model/harness/cost/latency redacted when `blind && !revealed`.
pub fn public_manifest_json(manifest: &RaceManifest) -> serde_json::Value {
    if !manifest.blind || manifest.revealed {
        return serde_json::to_value(manifest).unwrap_or(serde_json::Value::Null);
    }
    let mut cands: Vec<&RaceCandidate> = manifest.candidates.iter().collect();
    cands.sort_by_key(|c| c.blind_slot);
    let redacted: Vec<serde_json::Value> = cands
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "blind_slot": c.blind_slot,
                "blind_label": c.blind_label,
                "status": c.status,
                "diff_files": c.diff_files,
                "diff_added": c.diff_added,
                "diff_removed": c.diff_removed,
                "diff_path": c.diff_path,
                "verify": c.verify,
            })
        })
        .collect();
    serde_json::json!({
        "schema_version": manifest.schema_version,
        "race_id": manifest.race_id,
        "created_at_ms": manifest.created_at_ms,
        "cwd": manifest.cwd,
        "blind": true,
        "revealed": false,
        "verify_cmd": manifest.verify_cmd,
        "candidates": redacted,
    })
}

pub(super) fn candidate_display_name(c: &RaceCandidate, blind: bool) -> String {
    if blind {
        c.blind_label.clone()
    } else {
        format!(
            "{} ({}{})",
            c.id,
            c.harness,
            c.requested_model
                .as_deref()
                .map(|m| format!(":{m}"))
                .unwrap_or_default()
        )
    }
}

pub(super) fn format_candidate_summary(c: &RaceCandidate, blind: bool, timeout_sec: u64) -> String {
    match c.status {
        CandidateStatus::Done => {
            let v = match &c.verify {
                Some(vr) if vr.passed => " verify=PASS",
                Some(_) => " verify=FAIL",
                None => "",
            };
            format!(
                "done ({:.1}s, {} file(s) +{}/-{}{v})",
                c.wall_clock_ms as f64 / 1000.0,
                c.diff_files,
                c.diff_added,
                c.diff_removed
            )
        }
        CandidateStatus::TimedOut => format!("timed out after {timeout_sec}s"),
        CandidateStatus::AuthRequired => {
            if blind {
                "auth required (reveal for details)".to_owned()
            } else {
                format!(
                    "auth required: {}",
                    c.error.as_deref().unwrap_or("sign in required")
                )
            }
        }
        _ => {
            if blind {
                "failed (reveal for details)".to_owned()
            } else {
                format!("failed: {}", c.error.as_deref().unwrap_or("unknown error"))
            }
        }
    }
}

pub(super) fn output_manifest(manifest: &RaceManifest, out_dir: &Path, json: bool) -> Result<(), String> {
    if json {
        let val = public_manifest_json(manifest);
        let text = serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?;
        println!("{text}");
        return Ok(());
    }

    let mut ordered: Vec<&RaceCandidate> = manifest.candidates.iter().collect();
    ordered.sort_by_key(|c| c.blind_slot);
    let hide = manifest.blind && !manifest.revealed;

    println!(
        "Race {} ({}) — {}",
        manifest.race_id,
        if hide { "BLIND" } else { "REVEALED" },
        out_dir.display()
    );
    if hide {
        println!("{:<14} {:<14} {:<16} {:<10}", "Slot", "Status", "Diff", "Verify");
        for c in ordered {
            let diff = format!("{}f +{}/-{}", c.diff_files, c.diff_added, c.diff_removed);
            let ver = match &c.verify {
                Some(v) if v.passed => "PASS",
                Some(v) if v.timed_out => "TIMEOUT",
                Some(_) => "FAIL",
                None => "-",
            };
            println!(
                "{:<14} {:<14} {:<16} {:<10}",
                c.blind_label,
                format_status(c.status),
                diff,
                ver
            );
        }
        println!(
            "\nReveal identities: acc race reveal {}  |  Pick winner: acc race pick {} A --merge",
            out_dir.display(),
            out_dir.display()
        );
    } else {
        println!(
            "{:<12} {:<24} {:<10} {:<12} {:<16} {:<8} {:<8} {:<8}",
            "Slot", "Entry (Model)", "Harness", "Status", "Diff", "Verify", "Time", "Cost"
        );
        for c in ordered {
            let model = c
                .resolved_model
                .as_deref()
                .or(c.requested_model.as_deref())
                .unwrap_or("default");
            let name = format!("{} ({})", c.id, truncate(model, 16));
            let diff = format!("{}f +{}/-{}", c.diff_files, c.diff_added, c.diff_removed);
            let ver = match &c.verify {
                Some(v) if v.passed => "PASS",
                Some(v) if v.timed_out => "TIMEOUT",
                Some(_) => "FAIL",
                None => "-",
            };
            let time = format!("{:.1}s", c.wall_clock_ms as f64 / 1000.0);
            let cost = c
                .usage
                .as_ref()
                .and_then(|u| u.cost_usd)
                .map_or_else(|| "-".to_owned(), |v| format!("${v:.3}"));
            let picked_mark = if manifest.picked.as_ref().is_some_and(|p| p.candidate_id == c.id) {
                " *"
            } else {
                ""
            };
            println!(
                "{:<12} {:<24} {:<10} {:<12} {:<16} {:<8} {:<8} {:<8}{picked_mark}",
                c.blind_label,
                truncate(&name, 23),
                c.harness,
                format_status(c.status),
                diff,
                ver,
                time,
                cost
            );
        }
    }
    Ok(())
}

fn format_status(s: CandidateStatus) -> &'static str {
    match s {
        CandidateStatus::Queued => "queued",
        CandidateStatus::Running => "running",
        CandidateStatus::Done => "done",
        CandidateStatus::Failed => "failed",
        CandidateStatus::TimedOut => "timed_out",
        CandidateStatus::AuthRequired => "auth_required",
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn resolves_candidate_by_slot_letter_number_and_id() {
        let manifest = RaceManifest {
            schema_version: 1,
            race_id: "race-test".into(),
            created_at_ms: 0,
            cwd: "/tmp".into(),
            host_dest: "localhost".into(),
            blind: true,
            revealed: false,
            prompt: "hi".into(),
            system_prompt: None,
            attach_images: Vec::new(),
            ask_for_plan: false,
            verify_cmd: None,
            verify_timeout_sec: 120,
            timeout_sec: 300,
            concurrency: 2,
            use_worktree: true,
            worktree_base: None,
            worktree_fetch: false,
            sandbox: None,
            require_sandbox: false,
            policy: None,
            spend_cap: None,
            keep_sessions: false,
            labels: BTreeMap::new(),
            candidates: vec![
                RaceCandidate {
                    id: "claude-opus".into(),
                    label: "Claude Opus".into(),
                    blind_slot: 1,
                    blind_label: "Candidate B".into(),
                    harness: "claude".into(),
                    requested_model: Some("opus".into()),
                    resolved_model: Some("claude-opus-5-6".into()),
                    permission: None,
                    agent: None,
                    account: None,
                    launcher_args: Vec::new(),
                    program: None,
                    status: CandidateStatus::Done,
                    session_id: None,
                    worktree: None,
                    worktree_dir: None,
                    branch: None,
                    wall_clock_ms: 1234,
                    turns: 1,
                    usage: None,
                    diff_files: 1,
                    diff_added: 10,
                    diff_removed: 2,
                    diff_path: None,
                    verify: None,
                    error: None,
                    record_dir: "/tmp/rec".into(),
                },
                RaceCandidate {
                    id: "vibe-nano".into(),
                    label: "Mistral 5 Nano".into(),
                    blind_slot: 0,
                    blind_label: "Candidate A".into(),
                    harness: "vibe".into(),
                    requested_model: Some("mistral-5-nano".into()),
                    resolved_model: Some("mistral-5-0-nano".into()),
                    permission: None,
                    agent: None,
                    account: None,
                    launcher_args: Vec::new(),
                    program: None,
                    status: CandidateStatus::Done,
                    session_id: None,
                    worktree: None,
                    worktree_dir: None,
                    branch: None,
                    wall_clock_ms: 900,
                    turns: 1,
                    usage: None,
                    diff_files: 1,
                    diff_added: 5,
                    diff_removed: 0,
                    diff_path: None,
                    verify: None,
                    error: None,
                    record_dir: "/tmp/rec2".into(),
                },
            ],
            picked: None,
        };

        assert_eq!(resolve_candidate_selector(&manifest, "A").unwrap(), 1);
        assert_eq!(resolve_candidate_selector(&manifest, "b").unwrap(), 0);
        assert_eq!(resolve_candidate_selector(&manifest, "1").unwrap(), 1);
        assert_eq!(resolve_candidate_selector(&manifest, "Candidate B").unwrap(), 0);
        assert_eq!(resolve_candidate_selector(&manifest, "claude-opus").unwrap(), 0);

        let redacted = public_manifest_json(&manifest).to_string();
        assert!(!redacted.contains("claude-opus"));
        assert!(!redacted.contains("mistral-5-nano"));
        assert!(redacted.contains("Candidate A"));
        assert!(redacted.contains("Candidate B"));
    }
}
