//! Shared CLI argument parsers for sandbox, policy, and spend-cap options
//! reused across `acc run`, `acc race`, and other subcommands.

use acc_core::policy::Policy;
use acc_core::sandbox::{Preset, Sandbox};
use acc_core::session::{SpendCap, SpendUnit};

/// Parses `--sandbox`, `--sandbox-write`, `--sandbox-hide`,
/// `--sandbox-show-credentials`, and `--require-sandbox` into an optional
/// [`Sandbox`] configuration.
pub fn parse_sandbox(
    preset_raw: Option<&str>,
    write: &[String],
    hide: &[String],
    show_credentials: bool,
    require_sandbox: bool,
) -> Result<Option<Sandbox>, String> {
    let on =
        preset_raw.is_some() || !write.is_empty() || !hide.is_empty() || show_credentials || require_sandbox;
    if !on {
        return Ok(None);
    }
    let preset = match preset_raw.unwrap_or("workspace") {
        "workspace" => Preset::Workspace,
        "read-only" | "readonly" | "read_only" => Preset::ReadOnly,
        other => {
            return Err(format!(
                "unknown sandbox preset {other:?} (expected 'workspace' or 'read-only')"
            ));
        }
    };
    Ok(Some(Sandbox {
        preset,
        write: write.to_vec(),
        hide: hide.to_vec(),
        show_credentials,
    }))
}

/// Parses `--policy <JSON>` or `--policy-file <PATH>` into an optional [`Policy`].
pub fn load_policy(inline: Option<&str>, file: Option<&str>) -> Result<Option<Policy>, String> {
    match (inline, file) {
        (Some(_), Some(_)) => Err("pass either --policy or --policy-file, not both".into()),
        (Some(raw), None) => serde_json::from_str::<Policy>(raw)
            .map(Some)
            .map_err(|e| format!("invalid --policy JSON: {e}")),
        (None, Some(path)) => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("read policy {path}: {e}"))?;
            serde_json::from_str::<Policy>(&text)
                .map(Some)
                .map_err(|e| format!("invalid policy JSON in {path}: {e}"))
        }
        (None, None) => Ok(None),
    }
}

/// Parses `--spend-cap <AMOUNT:UNIT>` (`usd` or `credits`).
pub fn parse_spend_cap(raw: &str) -> Result<SpendCap, String> {
    let (amt, unit) = raw
        .split_once(':')
        .ok_or_else(|| format!("invalid --spend-cap {raw:?} (expected AMOUNT:usd or AMOUNT:credits)"))?;
    let amount: f64 = amt
        .trim()
        .parse()
        .map_err(|_| format!("invalid spend cap amount {amt:?}"))?;
    if !amount.is_finite() || amount <= 0.0 {
        return Err(format!("spend cap amount must be positive, got {amount}"));
    }
    let unit = match unit.trim().to_ascii_lowercase().as_str() {
        "usd" | "dollars" | "$" => SpendUnit::Usd,
        "credits" | "credit" => SpendUnit::Credits,
        other => return Err(format!("unknown spend unit {other:?} (expected usd or credits)")),
    };
    Ok(SpendCap { amount, unit })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_sandbox_presets_and_flags() {
        assert!(parse_sandbox(None, &[], &[], false, false).unwrap().is_none());

        let ws = parse_sandbox(Some("workspace"), &["/tmp".into()], &[], false, false)
            .unwrap()
            .unwrap();
        assert_eq!(ws.preset, Preset::Workspace);
        assert_eq!(ws.write, vec!["/tmp"]);

        let ro = parse_sandbox(Some("read-only"), &[], &[".env".into()], true, false)
            .unwrap()
            .unwrap();
        assert_eq!(ro.preset, Preset::ReadOnly);
        assert!(ro.show_credentials);

        assert!(parse_sandbox(Some("bogus"), &[], &[], false, false).is_err());
    }

    #[test]
    fn parses_spend_cap_and_rejects_invalid() {
        let usd = parse_spend_cap("2.5:usd").unwrap();
        assert_eq!(usd.unit, SpendUnit::Usd);
        assert!((usd.amount - 2.5).abs() < f64::EPSILON);

        let cr = parse_spend_cap("10:credits").unwrap();
        assert_eq!(cr.unit, SpendUnit::Credits);

        assert!(parse_spend_cap("0:usd").is_err());
        assert!(parse_spend_cap("-1:usd").is_err());
        assert!(parse_spend_cap("5:eur").is_err());
        assert!(parse_spend_cap("5").is_err());
    }

    #[test]
    fn rejects_both_inline_and_file_policy() {
        assert!(load_policy(Some("{}"), Some("a.json")).is_err());
        assert!(load_policy(None, None).unwrap().is_none());
    }
}
