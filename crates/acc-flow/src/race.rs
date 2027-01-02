//! Reusable blind-race primitives shared by `acc race` CLI and `acc-deck` Arena.
//!
//! Keeps blind slot shuffling, selector matching (`A` / `Candidate A` / `1` / `id`),
//! step-role mapping, `RunnerEvent` interpretation, and winner worktree merge/discard
//! in one single-responsibility module on top of [`crate::presets::race`].

use std::collections::BTreeMap;

#[cfg(feature = "runner")]
use acc_core::event::Usage;
use serde::{Deserialize, Serialize};

#[cfg(feature = "runner")]
use crate::engine::AgentFailureKind;

const SLOT_LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// Lifecycle status of one competitor in a race.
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

impl CandidateStatus {
    /// Canonical lowercase snake_case label matching serde serialization.
    pub fn as_str(self) -> &'static str {
        match self {
            CandidateStatus::Queued => "queued",
            CandidateStatus::Running => "running",
            CandidateStatus::Done => "done",
            CandidateStatus::Failed => "failed",
            CandidateStatus::TimedOut => "timed_out",
            CandidateStatus::AuthRequired => "auth_required",
        }
    }
}

/// Maps a step id inside [`crate::presets::race`] back to its candidate index and role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaceStepRole {
    Worktree(usize),
    Agent(usize),
    Verify(usize),
}

/// Builds the step-id lookup table matching the naming convention of
/// [`crate::presets::race`] (`<id>`, `<id>__wt`, `<id>__verify`).
pub fn race_step_roles<S: AsRef<str>>(candidate_ids: &[S]) -> BTreeMap<String, RaceStepRole> {
    let mut map = BTreeMap::new();
    for (idx, raw) in candidate_ids.iter().enumerate() {
        let id = raw.as_ref();
        map.insert(id.to_owned(), RaceStepRole::Agent(idx));
        map.insert(format!("{id}__wt"), RaceStepRole::Worktree(idx));
        map.insert(format!("{id}__verify"), RaceStepRole::Verify(idx));
    }
    map
}

/// Sanitizes an arbitrary label/model string into an ASCII `[a-z0-9_-]` identifier
/// (at most 40 chars, defaulting to `"entry"`).
pub fn sanitize_id(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "entry".to_owned()
    } else {
        trimmed.chars().take(40).collect()
    }
}

/// Human-facing blind slot label (`"Candidate A"`..`"Candidate Z"`, then `"Candidate 27"`…).
pub fn slot_label(slot: usize) -> String {
    if slot < SLOT_LETTERS.len() {
        format!("Candidate {}", SLOT_LETTERS[slot] as char)
    } else {
        format!("Candidate {}", slot + 1)
    }
}

/// Returns a random permutation of `0..n` for blind slot assignment.
pub fn shuffled_slots(n: usize) -> Vec<usize> {
    let mut slots: Vec<usize> = (0..n).collect();
    let mut seed = os_random_u64();
    for i in (1..n).rev() {
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let j = usize::try_from(z % ((i + 1) as u64)).unwrap_or(0);
        slots.swap(i, j);
    }
    slots
}

fn os_random_u64() -> u64 {
    #[cfg(unix)]
    {
        use std::io::Read as _;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let mut buf = [0u8; 8];
            if f.read_exact(&mut buf).is_ok() {
                return u64::from_le_bytes(buf);
            }
        }
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    ms ^ (u64::from(std::process::id()) << 32)
}

/// Resolves a candidate selector (`"A"`, `"Candidate A"`, 1-based `"1"`, or
/// case-insensitive candidate `id`) to its index inside `items`.
pub fn resolve_selector<T>(
    items: &[T],
    selector: &str,
    id_of: impl Fn(&T) -> &str,
    slot_of: impl Fn(&T) -> usize,
    blind_label_of: impl Fn(&T) -> &str,
) -> Option<usize> {
    let q = selector.trim();
    if q.is_empty() {
        return None;
    }
    let upper = q.to_ascii_uppercase();

    // 1. Single blind slot letter (A..Z)
    if upper.len() == 1 {
        let ch = upper.as_bytes()[0];
        if ch.is_ascii_uppercase() {
            let slot = usize::from(ch - b'A');
            if let Some(idx) = items.iter().position(|c| slot_of(c) == slot) {
                return Some(idx);
            }
        }
    }

    // 2. 1-based blind slot number ("1" -> slot 0)
    if let Ok(n) = q.parse::<usize>()
        && n >= 1
        && let Some(idx) = items.iter().position(|c| slot_of(c) == n - 1)
    {
        return Some(idx);
    }

    // 3. Full blind label ("Candidate A")
    if let Some(idx) = items
        .iter()
        .position(|c| blind_label_of(c).eq_ignore_ascii_case(q))
    {
        return Some(idx);
    }

    // 4. Exact or case-insensitive candidate id
    items.iter().position(|c| id_of(c).eq_ignore_ascii_case(q))
}

/// Normalized candidate state delta derived from a [`crate::runner::RunnerEvent`].
#[cfg(feature = "runner")]
#[derive(Debug, Clone)]
pub enum RaceUpdate {
    Started,
    WorktreePrepared {
        name: String,
        branch: String,
        cwd: Option<String>,
    },
    WorktreeFailed {
        error: String,
    },
    DiffCaptured {
        files: usize,
        added: usize,
        removed: usize,
        path: Option<String>,
    },
    AgentCompleted {
        text: String,
        session_id: Option<String>,
        resolved_model: Option<String>,
        turns: usize,
        wall_clock_ms: u64,
        usage: Option<Usage>,
        /// True when no further worktree/verify steps remain for this candidate.
        finished: bool,
    },
    AgentFailed {
        status: CandidateStatus,
        error: String,
        session_id: Option<String>,
        resolved_model: Option<String>,
        turns: usize,
        wall_clock_ms: u64,
        usage: Option<Usage>,
        finished: bool,
    },
    VerifyCompleted {
        passed: bool,
        exit_code: Option<i32>,
        timed_out: bool,
        duration_ms: u64,
        stdout: String,
        stderr: String,
        stdout_path: Option<String>,
        stderr_path: Option<String>,
        finished: bool,
    },
    UnexpectedFailure {
        error: Option<String>,
        finished: bool,
    },
}

/// Translates a [`crate::runner::RunnerEvent`] from a [`crate::presets::race`] run
/// into `(candidate_index, RaceUpdate)` so callers don't duplicate step-role dispatch.
#[cfg(feature = "runner")]
pub fn interpret_runner_event(
    step_roles: &BTreeMap<String, RaceStepRole>,
    use_worktree: bool,
    has_verify: bool,
    ev: &crate::runner::RunnerEvent,
) -> Option<(usize, RaceUpdate)> {
    use crate::engine::TaskOutcome;
    use crate::runner::RunnerEvent;

    match ev {
        RunnerEvent::ActionDispatched { step_id, kind, .. } => {
            let idx = match step_roles.get(step_id) {
                Some(RaceStepRole::Worktree(idx)) if kind == "worktree" => Some(*idx),
                Some(RaceStepRole::Agent(idx)) if !use_worktree => Some(*idx),
                _ => None,
            }?;
            Some((idx, RaceUpdate::Started))
        }
        RunnerEvent::TaskFinished {
            step_id,
            wall_ms,
            failure_kind,
            error,
            outcome,
            ..
        } => {
            let role = *step_roles.get(step_id)?;
            let out = outcome.as_deref()?;
            match (role, out) {
                (RaceStepRole::Worktree(idx), TaskOutcome::WorktreePrepared { worktree }) => Some((
                    idx,
                    RaceUpdate::WorktreePrepared {
                        name: worktree.name.clone(),
                        branch: worktree.branch.clone(),
                        cwd: worktree.cwd.clone(),
                    },
                )),
                (RaceStepRole::Worktree(idx), TaskOutcome::WorktreeFailed { error }) => {
                    Some((idx, RaceUpdate::WorktreeFailed { error: error.clone() }))
                }
                (RaceStepRole::Worktree(idx), TaskOutcome::DiffCaptured { diff }) => {
                    let (files, added, removed, path) = diff
                        .as_ref()
                        .map_or((0, 0, 0, None), |d| (d.files, d.added, d.removed, d.path.clone()));
                    Some((
                        idx,
                        RaceUpdate::DiffCaptured {
                            files,
                            added,
                            removed,
                            path,
                        },
                    ))
                }
                (
                    RaceStepRole::Agent(idx),
                    TaskOutcome::AgentCompleted {
                        text,
                        session_id,
                        resolved_model,
                        turns,
                        duration_ms,
                        usage,
                    },
                ) => Some((
                    idx,
                    RaceUpdate::AgentCompleted {
                        text: text.clone(),
                        session_id: session_id.clone(),
                        resolved_model: resolved_model.clone(),
                        turns: *turns,
                        wall_clock_ms: (*duration_ms).max(*wall_ms),
                        usage: usage.clone(),
                        finished: !use_worktree && !has_verify,
                    },
                )),
                (
                    RaceStepRole::Agent(idx),
                    TaskOutcome::AgentFailed {
                        error: err,
                        kind,
                        session_id,
                        resolved_model,
                        turns,
                        duration_ms,
                        usage,
                    },
                ) => {
                    let effective = failure_kind.unwrap_or(*kind);
                    let status = match effective {
                        AgentFailureKind::AuthRequired => CandidateStatus::AuthRequired,
                        AgentFailureKind::TimedOut => CandidateStatus::TimedOut,
                        AgentFailureKind::Error => CandidateStatus::Failed,
                    };
                    Some((
                        idx,
                        RaceUpdate::AgentFailed {
                            status,
                            error: err.clone(),
                            session_id: session_id.clone(),
                            resolved_model: resolved_model.clone(),
                            turns: *turns,
                            wall_clock_ms: (*duration_ms).max(*wall_ms),
                            usage: usage.clone(),
                            finished: !use_worktree,
                        },
                    ))
                }
                (
                    RaceStepRole::Verify(idx),
                    TaskOutcome::ShellCompleted {
                        stdout,
                        stderr,
                        exit_code,
                        timed_out,
                        duration_ms,
                        stdout_path,
                        stderr_path,
                    },
                ) => Some((
                    idx,
                    RaceUpdate::VerifyCompleted {
                        passed: *exit_code == Some(0) && !*timed_out,
                        exit_code: *exit_code,
                        timed_out: *timed_out,
                        duration_ms: *duration_ms,
                        stdout: stdout.clone(),
                        stderr: stderr.clone(),
                        stdout_path: stdout_path.clone(),
                        stderr_path: stderr_path.clone(),
                        finished: !use_worktree,
                    },
                )),
                (RaceStepRole::Worktree(idx) | RaceStepRole::Agent(idx) | RaceStepRole::Verify(idx), _) => {
                    Some((
                        idx,
                        RaceUpdate::UnexpectedFailure {
                            error: error.clone(),
                            finished: !use_worktree,
                        },
                    ))
                }
            }
        }
        RunnerEvent::FlowStarted { .. }
        | RunnerEvent::StepSessionUpdate { .. }
        | RunnerEvent::MergeWorktree { .. }
        | RunnerEvent::FlowFinished { .. } => None,
    }
}

/// Options for integrating a winning candidate's worktree and cleaning up losers.
#[cfg(feature = "runner")]
#[derive(Debug, Clone)]
pub struct PickWorktreeOptions<'a> {
    pub merge: bool,
    pub squash: bool,
    pub discard_others: bool,
    pub message: &'a str,
}

/// Merges `winner_worktree` (if `opts.merge || opts.squash`) and optionally discards
/// `other_worktrees` on `host`. Returns `Ok(merged)`.
#[cfg(feature = "runner")]
pub async fn apply_pick_worktrees(
    host: &acc_ssh::Host,
    winner_worktree: Option<&str>,
    other_worktrees: &[String],
    opts: &PickWorktreeOptions<'_>,
) -> Result<bool, String> {
    let do_merge = opts.merge || opts.squash;
    if do_merge {
        let wt = winner_worktree.ok_or_else(|| "selected candidate has no worktree to merge".to_owned())?;
        let script = acc_core::worktree::merge_script(wt, opts.message, opts.squash);
        host.exec(&script, b"")
            .await
            .and_then(acc_ssh::Output::ok)
            .map_err(|e| format!("merge worktree {wt}: {e}"))?;
    }
    if opts.discard_others {
        for wt in other_worktrees {
            let script = acc_core::worktree::discard_script(wt);
            let _ = host.exec(&script, b"").await;
        }
    }
    Ok(do_merge)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn shuffled_slots_is_valid_permutation_and_labels_format() {
        let mut s = shuffled_slots(6);
        s.sort_unstable();
        assert_eq!(s, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(slot_label(0), "Candidate A");
        assert_eq!(slot_label(25), "Candidate Z");
        assert_eq!(slot_label(26), "Candidate 27");
    }

    #[test]
    fn resolves_selectors_by_letter_number_label_and_id() {
        let items = [
            ("claude-opus", 1usize, "Candidate B"),
            ("vibe-nano", 0, "Candidate A"),
        ];
        let find = |q: &str| resolve_selector(&items, q, |x| x.0, |x| x.1, |x| x.2);
        assert_eq!(find("A"), Some(1));
        assert_eq!(find("b"), Some(0));
        assert_eq!(find("1"), Some(1));
        assert_eq!(find("Candidate B"), Some(0));
        assert_eq!(find("claude-opus"), Some(0));
        assert_eq!(find("missing"), None);
    }
}
