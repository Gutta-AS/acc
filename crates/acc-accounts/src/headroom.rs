//! Which of a harness's accounts has the most quota left, for a client to
//! offer when one runs out. acc never switches by itself: the client sends
//! `Command::SwitchAccount` with the profile the user (or its own rule)
//! picks.

use acc_core::event::Quota;
use acc_core::harness::Harness;
use acc_core::usage::UsageRollup;
use serde::{Deserialize, Serialize};

/// One account of a harness and how much of its quota is used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Headroom {
    /// The account profile (`None`: the default login).
    pub profile: Option<String>,
    /// The account the harness named, when it did.
    pub account: Option<String>,
    pub quota: Option<Quota>,
    /// The fullest window's use, 0–100: what runs out first. `None`
    /// without a reading.
    pub used_percent: Option<f64>,
}

/// `harness`'s accounts in `rollup`, the one with the most quota left
/// first; accounts with no reading come last, in roll-up order.
pub fn headroom(rollup: &UsageRollup, harness: Harness) -> Vec<Headroom> {
    let mut out: Vec<Headroom> = rollup
        .accounts
        .iter()
        .filter(|a| a.harness == harness)
        .map(|a| Headroom {
            profile: a.profile.clone(),
            account: a.account.clone(),
            used_percent: a.quota.as_ref().and_then(|q| {
                q.windows
                    .iter()
                    .filter_map(|w| w.used_percent)
                    .fold(None, |m: Option<f64>, p| Some(m.map_or(p, |m| m.max(p))))
            }),
            quota: a.quota.clone(),
        })
        .collect();
    // Stable: equal readings keep roll-up order.
    out.sort_by(|a, b| match (a.used_percent, b.used_percent) {
        (Some(x), Some(y)) => x.total_cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use acc_core::event::QuotaWindow;
    use acc_core::usage::{UsageRecord, roll_up};

    #[test]
    fn most_left_first() {
        let record = |id: &str, profile: Option<&str>, used: Option<f64>| UsageRecord {
            session_id: id.into(),
            harness: Harness::Claude,
            buckets: Vec::new(),
            quota: used.map(|u| Quota {
                windows: vec![
                    QuotaWindow {
                        id: "five_hour".into(),
                        used_percent: Some(u),
                        ..QuotaWindow::default()
                    },
                    QuotaWindow {
                        id: "seven_day".into(),
                        used_percent: Some(10.0),
                        ..QuotaWindow::default()
                    },
                ],
                ..Quota::default()
            }),
            quota_at_ms: Some(1),
            profile: profile.map(str::to_owned),
        };
        let rollup = roll_up(
            &[
                record("a", None, Some(97.0)),
                record("b", Some("work"), Some(5.0)),
                record("c", Some("spare"), None),
            ],
            0,
        );
        let ranked = headroom(&rollup, Harness::Claude);
        let order: Vec<_> = ranked.iter().map(|h| h.profile.as_deref()).collect();
        assert_eq!(order, [Some("work"), None, Some("spare")]);
        assert_eq!(ranked[0].used_percent, Some(10.0));
        assert!(headroom(&rollup, Harness::Codex).is_empty());
    }
}
