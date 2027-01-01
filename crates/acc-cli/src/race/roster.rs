//! Competitor roster loading, `--entry` parsing, id sanitization, and blind slot shuffling.

use std::collections::HashSet;
use std::fs;

use serde::{Deserialize, Serialize};

use crate::host::{now_ms, parse_harness, short_name};

const SLOT_LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// One competitor entry loaded from `--entry` or `--roster`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RosterEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    pub harness: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub permission: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub launcher_args: Vec<String>,
    #[serde(default)]
    pub program: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

pub(super) fn load_entries(
    cli_entries: &[String],
    roster_path: Option<&str>,
    only: Option<&str>,
    default_permission: Option<&str>,
) -> Result<Vec<RosterEntry>, String> {
    let mut all = Vec::new();
    if let Some(path) = roster_path {
        let text = fs::read_to_string(path).map_err(|e| format!("read roster {path}: {e}"))?;
        let parsed = parse_roster_json(&text)?;
        all.extend(parsed.into_iter().filter(|e| e.enabled));
    }
    for raw in cli_entries {
        all.push(parse_entry_spec(raw)?);
    }

    if let Some(filter_raw) = only {
        let wanted: HashSet<String> = filter_raw
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        all.retain(|e| wanted.contains(&e.id));
    }

    let mut seen = HashSet::new();
    for entry in &mut all {
        let h = parse_harness(&entry.harness)?;
        entry.harness = short_name(h);
        if entry.permission.is_none() {
            entry.permission = default_permission.map(str::to_owned);
        }
        let base_id = if entry.id.trim().is_empty() {
            default_entry_id(&entry.harness, entry.model.as_deref())
        } else {
            sanitize_id(&entry.id)
        };
        let mut unique = base_id.clone();
        let mut n = 2usize;
        while !seen.insert(unique.clone()) {
            unique = format!("{base_id}-{n}");
            n += 1;
        }
        entry.id = unique;
    }

    Ok(all)
}

/// Parses `--entry` strings: `harness`, `harness:model`, or `id=harness:model`.
pub fn parse_entry_spec(raw: &str) -> Result<RosterEntry, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty --entry specification".into());
    }
    let (explicit_id, rest) = match raw.split_once('=') {
        Some((id, rhs)) if !id.is_empty() && !id.contains(':') => (Some(id.trim()), rhs.trim()),
        _ => (None, raw),
    };
    let (harness_str, model) = match rest.split_once(':') {
        Some((h, m)) if !m.trim().is_empty() => (h.trim(), Some(m.trim().to_owned())),
        Some((h, _)) => (h.trim(), None),
        None => (rest, None),
    };
    let h = parse_harness(harness_str)?;
    let canonical = short_name(h);
    let id = explicit_id
        .map(sanitize_id)
        .unwrap_or_else(|| default_entry_id(&canonical, model.as_deref()));
    Ok(RosterEntry {
        id,
        label: None,
        harness: canonical,
        model,
        permission: None,
        agent: None,
        account: None,
        launcher_args: Vec::new(),
        program: None,
        enabled: true,
    })
}

/// Parses a roster JSON file: bare array `[...]`, `{ "entries": [...] }`, or `{ "competitors": [...] }`.
pub fn parse_roster_json(text: &str) -> Result<Vec<RosterEntry>, String> {
    let val: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("invalid roster JSON: {e}"))?;
    let arr = if val.is_array() {
        val
    } else if let Some(v) = val.get("entries") {
        v.clone()
    } else if let Some(v) = val.get("competitors") {
        v.clone()
    } else {
        return Err("roster JSON must be an array or an object with 'entries' or 'competitors'".into());
    };
    serde_json::from_value(arr).map_err(|e| format!("invalid roster entries: {e}"))
}

fn default_entry_id(harness: &str, model: Option<&str>) -> String {
    match model {
        Some(m) => {
            let tail = m.rsplit('/').next().unwrap_or(m);
            sanitize_id(&format!("{harness}-{tail}"))
        }
        None => sanitize_id(harness),
    }
}

pub(super) fn sanitize_id(s: &str) -> String {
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

pub(super) fn make_race_id(name: Option<&str>) -> String {
    let ms = now_ms();
    let suffix = format!("{:x}", ms & 0xffff_ffff);
    match name.map(sanitize_id).filter(|s| !s.is_empty()) {
        Some(slug) => format!("race-{slug}-{suffix}"),
        None => format!("race-{suffix}"),
    }
}

pub(super) fn make_worktree_name(race_id: &str, cand_id: &str) -> String {
    let r_tail: String = race_id
        .chars()
        .rev()
        .take(18)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let raw = format!("r_{r_tail}_{cand_id}");
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(60)
        .collect()
}

pub(super) fn slot_label(slot: usize) -> String {
    if slot < SLOT_LETTERS.len() {
        format!("Candidate {}", SLOT_LETTERS[slot] as char)
    } else {
        format!("Candidate {}", slot + 1)
    }
}

pub(super) fn shuffled_slots(n: usize) -> Vec<usize> {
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
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let mut buf = [0u8; 8];
            if f.read_exact(&mut buf).is_ok() {
                return u64::from_le_bytes(buf);
            }
        }
    }
    now_ms() ^ (u64::from(std::process::id()) << 32)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_entry_specs_in_all_forms() {
        let a = parse_entry_spec("claude").unwrap();
        assert_eq!(a.harness, "claude");
        assert_eq!(a.model, None);
        assert_eq!(a.id, "claude");

        let b = parse_entry_spec("opencode:opencode-go/glm-5.3").unwrap();
        assert_eq!(b.harness, "opencode");
        assert_eq!(b.model.as_deref(), Some("opencode-go/glm-5.3"));
        assert_eq!(b.id, "opencode-glm-5-3");

        let c = parse_entry_spec("fast=vibe:mistral-5-nano").unwrap();
        assert_eq!(c.id, "fast");
        assert_eq!(c.harness, "vibe");
        assert_eq!(c.model.as_deref(), Some("mistral-5-nano"));
    }

    #[test]
    fn parses_roster_json_shapes() {
        let bare = r#"[{"harness":"claude","model":"opus"},{"harness":"vibe","model":"mistral-5-nano"}]"#;
        assert_eq!(parse_roster_json(bare).unwrap().len(), 2);

        let wrapped = r#"{"competitors":[{"id":"a","harness":"codex","model":"gpt-6.3-astra","enabled":true},{"id":"b","harness":"claude","enabled":false}]}"#;
        let entries = parse_roster_json(wrapped).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].enabled);
        assert!(!entries[1].enabled);
    }

    #[test]
    fn shuffled_slots_is_a_valid_permutation() {
        let mut s = shuffled_slots(9);
        s.sort_unstable();
        assert_eq!(s, (0..9).collect::<Vec<_>>());
    }
}
