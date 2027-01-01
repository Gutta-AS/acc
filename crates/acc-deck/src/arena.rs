//! Blind coding arena powered by `acc_flow::presets::race` + `FlowRunner`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use acc_core::Harness;
use acc_core::event::Usage;
use acc_flow::presets::{RaceCompetitor, race as race_node};
use acc_flow::runner::{FlowRunner, GateDecision, RunnerConfig, RunnerEvent};
use acc_flow::{AgentDefaults, AgentFailureKind, FlowEngine, TaskOutcome, Workflow, template};
use acc_sync::host_sync::SyncEngine;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

static RACE_SEQ: AtomicU64 = AtomicU64::new(1);
const SLOT_LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";

#[derive(Debug, Clone, Deserialize)]
pub struct CompetitorInput {
    pub id: Option<String>,
    pub harness: String,
    pub model: Option<String>,
    pub permission: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StartRaceRequest {
    #[serde(default = "default_host")]
    pub host_id: String,
    pub cwd: Option<String>,
    pub prompt: String,
    pub competitors: Vec<CompetitorInput>,
    pub verify_cmd: Option<String>,
    #[serde(default = "default_verify_timeout")]
    pub verify_timeout_secs: u64,
    #[serde(default = "default_true")]
    pub use_worktree: bool,
    #[serde(default = "default_true")]
    pub blind: bool,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_host() -> String {
    "local".to_owned()
}
fn default_true() -> bool {
    true
}
fn default_verify_timeout() -> u64 {
    120
}
fn default_concurrency() -> usize {
    4
}
fn default_timeout() -> u64 {
    300
}

#[derive(Debug, Clone, Deserialize)]
pub struct PickRaceRequest {
    pub candidate_id: String,
    #[serde(default)]
    pub merge: bool,
    #[serde(default)]
    pub squash: bool,
    #[serde(default)]
    pub discard_others: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArenaVerify {
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub output_preview: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArenaCandidate {
    pub id: String,
    pub blind_slot: usize,
    pub blind_label: String,
    pub harness: String,
    pub requested_model: Option<String>,
    pub resolved_model: Option<String>,
    pub status: String,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub wall_clock_ms: u64,
    pub turns: usize,
    pub usage: Option<Usage>,
    pub diff_files: usize,
    pub diff_added: usize,
    pub diff_removed: usize,
    pub diff_text: String,
    pub response_text: String,
    pub verify: Option<ArenaVerify>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArenaRace {
    pub id: String,
    pub host_id: String,
    pub cwd: String,
    pub prompt: String,
    pub verify_cmd: Option<String>,
    pub blind: bool,
    pub revealed: bool,
    pub picked_id: Option<String>,
    pub merged: bool,
    pub created_at_ms: u64,
    pub candidates: Vec<ArenaCandidate>,
}

impl ArenaRace {
    /// Returns a JSON view redacting harness/model/cost/latency while blind & unrevealed.
    pub fn public_view(&self) -> serde_json::Value {
        let hide = self.blind && !self.revealed;
        let mut ordered: Vec<&ArenaCandidate> = self.candidates.iter().collect();
        ordered.sort_by_key(|c| c.blind_slot);

        let cands: Vec<serde_json::Value> = ordered
            .into_iter()
            .map(|c| {
                if hide {
                    serde_json::json!({
                        "selector": c.blind_label,
                        "blind_slot": c.blind_slot,
                        "blind_label": c.blind_label,
                        "status": c.status,
                        "diff_files": c.diff_files,
                        "diff_added": c.diff_added,
                        "diff_removed": c.diff_removed,
                        "diff_text": c.diff_text,
                        "response_text": c.response_text,
                        "verify": c.verify,
                        "has_worktree": c.worktree.is_some(),
                    })
                } else {
                    serde_json::json!({
                        "selector": c.id,
                        "id": c.id,
                        "blind_slot": c.blind_slot,
                        "blind_label": c.blind_label,
                        "harness": c.harness,
                        "requested_model": c.requested_model,
                        "resolved_model": c.resolved_model,
                        "status": c.status,
                        "worktree": c.worktree,
                        "branch": c.branch,
                        "wall_clock_ms": c.wall_clock_ms,
                        "turns": c.turns,
                        "usage": c.usage,
                        "diff_files": c.diff_files,
                        "diff_added": c.diff_added,
                        "diff_removed": c.diff_removed,
                        "diff_text": c.diff_text,
                        "response_text": c.response_text,
                        "verify": c.verify,
                        "error": c.error,
                        "has_worktree": c.worktree.is_some(),
                    })
                }
            })
            .collect();

        serde_json::json!({
            "id": self.id,
            "host_id": self.host_id,
            "cwd": self.cwd,
            "prompt": self.prompt,
            "verify_cmd": self.verify_cmd,
            "blind": self.blind,
            "revealed": self.revealed,
            "picked_id": self.picked_id,
            "merged": self.merged,
            "created_at_ms": self.created_at_ms,
            "candidates": cands,
        })
    }
}

#[derive(Debug, Default, Clone)]
pub struct ArenaManager {
    races: Arc<RwLock<BTreeMap<String, ArenaRace>>>,
}

#[derive(Debug, Clone, Copy)]
enum StepRole {
    Worktree(usize),
    Agent(usize),
    Verify(usize),
}

impl ArenaManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn list(&self) -> Vec<serde_json::Value> {
        let mut items: Vec<ArenaRace> = self.races.read().await.values().cloned().collect();
        items.sort_by_key(|b| std::cmp::Reverse(b.created_at_ms));
        items.iter().map(ArenaRace::public_view).collect()
    }

    pub async fn reveal(&self, race_id: &str) -> Result<serde_json::Value, String> {
        let mut guard = self.races.write().await;
        let race = guard
            .get_mut(race_id)
            .ok_or_else(|| format!("unknown race {race_id:?}"))?;
        race.revealed = true;
        Ok(race.public_view())
    }

    pub async fn pick(
        &self,
        sync: &SyncEngine,
        race_id: &str,
        req: PickRaceRequest,
    ) -> Result<serde_json::Value, String> {
        let (host_id, winner_id, winner_wt, other_wts) = {
            let guard = self.races.read().await;
            let race = guard
                .get(race_id)
                .ok_or_else(|| format!("unknown race {race_id:?}"))?;
            let q = req.candidate_id.trim();
            let winner = race
                .candidates
                .iter()
                .find(|c| c.id.eq_ignore_ascii_case(q) || c.blind_label.eq_ignore_ascii_case(q))
                .ok_or_else(|| format!("candidate {q:?} not found"))?;
            let others: Vec<String> = race
                .candidates
                .iter()
                .filter(|c| c.id != winner.id)
                .filter_map(|c| c.worktree.clone())
                .collect();
            (
                race.host_id.clone(),
                winner.id.clone(),
                winner.worktree.clone(),
                others,
            )
        };

        let do_merge = req.merge || req.squash;
        if do_merge || req.discard_others {
            let host = sync
                .host(&host_id)
                .await
                .ok_or_else(|| format!("unknown host {host_id:?}"))?;
            if do_merge {
                let wt = winner_wt
                    .as_deref()
                    .ok_or_else(|| format!("candidate {winner_id:?} has no worktree to merge"))?;
                let msg = req
                    .message
                    .unwrap_or_else(|| format!("acc-deck arena pick: {winner_id} ({race_id})"));
                let script = acc_core::worktree::merge_script(wt, &msg, req.squash);
                host.exec(&script, b"")
                    .await
                    .and_then(acc_ssh::Output::ok)
                    .map_err(|e| format!("merge worktree {wt}: {e}"))?;
            }
            if req.discard_others {
                for wt in other_wts {
                    let script = acc_core::worktree::discard_script(&wt);
                    let _ = host.exec(&script, b"").await;
                }
            }
        }

        let mut guard = self.races.write().await;
        let race = guard
            .get_mut(race_id)
            .ok_or_else(|| format!("unknown race {race_id:?}"))?;
        race.revealed = true;
        race.picked_id = Some(winner_id);
        race.merged |= do_merge;
        Ok(race.public_view())
    }

    pub async fn start(
        &self,
        sync: SyncEngine,
        default_cwd: &str,
        req: StartRaceRequest,
    ) -> Result<serde_json::Value, String> {
        if req.prompt.trim().is_empty() {
            return Err("prompt is empty".into());
        }
        if req.competitors.is_empty() {
            return Err("select at least one competitor".into());
        }
        let host = sync
            .host(&req.host_id)
            .await
            .ok_or_else(|| format!("unknown host {:?}", req.host_id))?;

        let seq = RACE_SEQ.fetch_add(1, Ordering::Relaxed);
        let race_id = format!("arena-{:x}-{seq}", now_ms() & 0xffff_ffff);
        let cwd = req.cwd.unwrap_or_else(|| default_cwd.to_owned());
        let out_dir = std::env::temp_dir().join("acc-deck-arenas").join(&race_id);
        let _ = fs::create_dir_all(&out_dir);

        let slots = if req.blind {
            shuffled_slots(req.competitors.len())
        } else {
            (0..req.competitors.len()).collect()
        };

        let mut candidates = Vec::with_capacity(req.competitors.len());
        let mut flow_competitors = Vec::with_capacity(req.competitors.len());
        let mut step_roles: BTreeMap<String, StepRole> = BTreeMap::new();
        let mut artifact_dirs: BTreeMap<String, PathBuf> = BTreeMap::new();

        for (idx, comp) in req.competitors.iter().enumerate() {
            let harness: Harness = comp
                .harness
                .parse()
                .map_err(|e: acc_core::harness::ParseHarnessError| e.to_string())?;
            let slug = harness.slug().to_owned();
            let cid = comp
                .id
                .as_deref()
                .map(sanitize_id)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{slug}-{}", idx + 1));
            let wt_name = req
                .use_worktree
                .then(|| format!("ar_{}_{cid}", &race_id[race_id.len().saturating_sub(10)..]));
            let cand_dir = out_dir.join(&cid);
            let wt_step = format!("{cid}__wt");
            let ver_step = format!("{cid}__verify");

            step_roles.insert(cid.clone(), StepRole::Agent(idx));
            step_roles.insert(wt_step.clone(), StepRole::Worktree(idx));
            step_roles.insert(ver_step.clone(), StepRole::Verify(idx));
            artifact_dirs.insert(cid.clone(), cand_dir.clone());
            artifact_dirs.insert(wt_step, cand_dir.clone());
            artifact_dirs.insert(ver_step, cand_dir);

            let slot = slots[idx];
            candidates.push(ArenaCandidate {
                id: cid.clone(),
                blind_slot: slot,
                blind_label: slot_label(slot),
                harness: slug,
                requested_model: comp.model.clone(),
                resolved_model: None,
                status: "queued".into(),
                worktree: None,
                branch: None,
                wall_clock_ms: 0,
                turns: 0,
                usage: None,
                diff_files: 0,
                diff_added: 0,
                diff_removed: 0,
                diff_text: String::new(),
                response_text: String::new(),
                verify: None,
                error: None,
            });

            flow_competitors.push(RaceCompetitor {
                id: cid,
                harness,
                model: comp.model.clone(),
                permission: comp.permission.clone(),
                agent: None,
                account: None,
                launcher: None,
                worktree_name: wt_name,
                verify_env: BTreeMap::new(),
                labels: BTreeMap::from([("acc_deck_arena".into(), race_id.clone())]),
            });
        }

        let race_record = ArenaRace {
            id: race_id.clone(),
            host_id: req.host_id.clone(),
            cwd: cwd.clone(),
            prompt: req.prompt.clone(),
            verify_cmd: req.verify_cmd.clone(),
            blind: req.blind,
            revealed: !req.blind,
            picked_id: None,
            merged: false,
            created_at_ms: now_ms(),
            candidates,
        };
        let initial_view = race_record.public_view();
        self.races.write().await.insert(race_id.clone(), race_record);

        let verify = req
            .verify_cmd
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|cmd| (template::escape_literal(cmd), req.verify_timeout_secs));
        let root = race_node(
            "arena",
            flow_competitors,
            template::escape_literal(&req.prompt),
            None,
            Vec::new(),
            false,
            req.use_worktree,
            None,
            false,
            verify,
            req.concurrency.max(1),
        );
        let wf = Workflow::builder(&race_id)
            .defaults(AgentDefaults::default().timeout_secs(req.timeout_secs))
            .root(root);
        let engine = FlowEngine::new(&race_id, wf, BTreeMap::new()).map_err(|e| e.to_string())?;

        let races_bg = self.races.clone();
        let race_id_bg = race_id.clone();
        let timeout_secs = req.timeout_secs;

        tokio::spawn(async move {
            let mut cfg = RunnerConfig::new(&cwd);
            cfg.out_dir = Some(out_dir);
            cfg.artifact_dirs = artifact_dirs;
            cfg.write_report = false;
            cfg.record_wire = true;
            cfg.default_timeout_secs = timeout_secs;
            cfg.auto_approve_gates = true;

            let handle = tokio::runtime::Handle::current();
            let _ = FlowRunner::run(
                engine,
                host,
                cfg,
                move |ev| {
                    let races_c = races_bg.clone();
                    let rid = race_id_bg.clone();
                    let roles = step_roles.clone();
                    match ev {
                        RunnerEvent::ActionDispatched { step_id, kind, .. } => {
                            let idx = match roles.get(&step_id) {
                                Some(StepRole::Worktree(i)) if kind == "worktree" => Some(*i),
                                Some(StepRole::Agent(i)) => Some(*i),
                                _ => None,
                            };
                            if let Some(i) = idx {
                                handle.spawn(async move {
                                    if let Some(r) = races_c.write().await.get_mut(&rid)
                                        && let Some(c) = r.candidates.get_mut(i)
                                    {
                                        c.status = "running".into();
                                    }
                                });
                            }
                        }
                        RunnerEvent::TaskFinished {
                            step_id,
                            wall_ms,
                            failure_kind,
                            outcome,
                            ..
                        } => {
                            let (Some(&role), Some(out)) = (roles.get(&step_id), outcome) else {
                                return;
                            };
                            handle.spawn(async move {
                                let mut guard = races_c.write().await;
                                let Some(r) = guard.get_mut(&rid) else {
                                    return;
                                };
                                match (role, *out) {
                                    (StepRole::Worktree(i), TaskOutcome::WorktreePrepared { worktree }) => {
                                        if let Some(c) = r.candidates.get_mut(i) {
                                            c.worktree = Some(worktree.name);
                                            c.branch = Some(worktree.branch);
                                        }
                                    }
                                    (StepRole::Worktree(i), TaskOutcome::WorktreeFailed { error }) => {
                                        if let Some(c) = r.candidates.get_mut(i) {
                                            c.status = "failed".into();
                                            c.error = Some(error);
                                        }
                                    }
                                    (StepRole::Worktree(i), TaskOutcome::DiffCaptured { diff }) => {
                                        if let Some(c) = r.candidates.get_mut(i)
                                            && let Some(d) = diff
                                        {
                                            c.diff_files = d.files;
                                            c.diff_added = d.added;
                                            c.diff_removed = d.removed;
                                            if let Some(p) = d.path
                                                && let Ok(text) = fs::read_to_string(&p)
                                            {
                                                c.diff_text = text;
                                            }
                                        }
                                    }
                                    (
                                        StepRole::Agent(i),
                                        TaskOutcome::AgentCompleted {
                                            text,
                                            resolved_model,
                                            turns,
                                            duration_ms,
                                            usage,
                                            ..
                                        },
                                    ) => {
                                        if let Some(c) = r.candidates.get_mut(i) {
                                            c.status = "done".into();
                                            c.response_text = text;
                                            c.resolved_model = resolved_model;
                                            c.turns = turns;
                                            c.wall_clock_ms = duration_ms.max(wall_ms);
                                            c.usage = usage;
                                        }
                                    }
                                    (
                                        StepRole::Agent(i),
                                        TaskOutcome::AgentFailed {
                                            error,
                                            kind,
                                            resolved_model,
                                            turns,
                                            duration_ms,
                                            usage,
                                            ..
                                        },
                                    ) => {
                                        if let Some(c) = r.candidates.get_mut(i) {
                                            let eff = failure_kind.unwrap_or(kind);
                                            c.status = match eff {
                                                AgentFailureKind::AuthRequired => "auth_required",
                                                AgentFailureKind::TimedOut => "timed_out",
                                                AgentFailureKind::Error => "failed",
                                            }
                                            .into();
                                            c.resolved_model = resolved_model;
                                            c.turns = turns;
                                            c.wall_clock_ms = duration_ms.max(wall_ms);
                                            c.usage = usage;
                                            c.error = Some(error);
                                        }
                                    }
                                    (
                                        StepRole::Verify(i),
                                        TaskOutcome::ShellCompleted {
                                            stdout,
                                            stderr,
                                            exit_code,
                                            timed_out,
                                            duration_ms,
                                            ..
                                        },
                                    ) => {
                                        if let Some(c) = r.candidates.get_mut(i) {
                                            let preview = if stderr.trim().is_empty() {
                                                stdout
                                            } else {
                                                format!("{stdout}\n{stderr}")
                                            };
                                            c.verify = Some(ArenaVerify {
                                                passed: exit_code == Some(0) && !timed_out,
                                                exit_code,
                                                timed_out,
                                                duration_ms,
                                                output_preview: preview.chars().take(4000).collect(),
                                            });
                                        }
                                    }
                                    _ => {}
                                }
                            });
                        }
                        _ => {}
                    }
                },
                |_| GateDecision {
                    approved: true,
                    feedback: None,
                },
            )
            .await;
        });

        Ok(initial_view)
    }
}

fn sanitize_id(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect::<String>()
        .to_ascii_lowercase()
}

fn slot_label(slot: usize) -> String {
    if slot < SLOT_LETTERS.len() {
        format!("Candidate {}", SLOT_LETTERS[slot] as char)
    } else {
        format!("Candidate {}", slot + 1)
    }
}

fn shuffled_slots(n: usize) -> Vec<usize> {
    let mut slots: Vec<usize> = (0..n).collect();
    let mut seed = now_ms() ^ (u64::from(std::process::id()) << 32);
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

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
