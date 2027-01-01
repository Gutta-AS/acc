//! `acc policy`: sync permission rules into native harness settings and test matching.

use std::process::ExitCode;

use acc_core::policy::{self, Policy, Request, Rule};
use clap::{Args, Subcommand};

use crate::host::{HostArgs, Target, parse_harness};

#[derive(Debug, Clone, Args)]
pub struct PolicyArgs {
    #[command(subcommand)]
    pub command: PolicyCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum PolicyCmd {
    /// Merge ACC policy rules into a harness's native settings file on the host.
    Sync {
        harness: String,
        cwd: String,
        /// `Rule` JSON object (repeatable).
        #[arg(long = "rule", value_name = "JSON")]
        rules: Vec<String>,
        /// JSON file containing a `Policy` (`{"rules":[...]}`) or an array of `Rule`s.
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        /// Print the merged file without writing it.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Evaluate a policy against a JSON `Request` locally.
    Test {
        #[arg(long = "rule", value_name = "JSON")]
        rules: Vec<String>,
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        /// `policy::Request` JSON object.
        #[arg(long, value_name = "JSON")]
        request: String,
        #[arg(long, default_value = ".")]
        cwd: String,
    },
}

fn load_rules(rule_args: &[String], file: Option<&str>) -> Result<Vec<Rule>, String> {
    let mut rules = Vec::new();
    if let Some(path) = file {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        if let Ok(pol) = serde_json::from_str::<Policy>(&text) {
            rules.extend(pol.rules);
        } else {
            let list: Vec<Rule> =
                serde_json::from_str(&text).map_err(|e| format!("invalid policy/rules JSON {path}: {e}"))?;
            rules.extend(list);
        }
    }
    for raw in rule_args {
        let r: Rule = serde_json::from_str(raw).map_err(|e| format!("invalid --rule JSON: {e}"))?;
        rules.push(r);
    }
    Ok(rules)
}

pub fn run_policy(args: PolicyArgs) -> Result<ExitCode, String> {
    match args.command {
        PolicyCmd::Sync {
            harness,
            cwd,
            rules,
            file,
            dry_run,
            host,
        } => {
            let h = parse_harness(&harness)?;
            let rules = load_rules(&rules, file.as_deref())?;
            let target = Target::connect(&host)?;
            let cwd = target.resolve_cwd(&cwd)?;
            let read_script = policy::settings_read_script(h, &cwd)
                .ok_or_else(|| format!("{} has no native permission rules file", h.display_name()))?;
            let write_script = policy::settings_write_script(h, &cwd)
                .ok_or_else(|| format!("{} has no native permission rules file", h.display_name()))?;
            let existing = target.exec_ok(&read_script, b"")?.stdout_str();
            let (merged, skipped) =
                policy::merge_settings(h, &existing, &rules, &cwd).map_err(|e| e.to_string())?;
            if !skipped.is_empty() {
                eprintln!(
                    "acc: {} rule(s) not representable by {} (indexes: {:?})",
                    skipped.len(),
                    h.display_name(),
                    skipped
                );
            }
            if dry_run {
                print!("{merged}");
            } else {
                target.exec_ok(&write_script, merged.as_bytes())?;
                println!(
                    "synced {} rule(s) into {}",
                    rules.len() - skipped.len(),
                    h.display_name()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        PolicyCmd::Test {
            rules,
            file,
            request,
            cwd,
        } => {
            let policy = Policy {
                rules: load_rules(&rules, file.as_deref())?,
            };
            let req: Request =
                serde_json::from_str(&request).map_err(|e| format!("invalid --request JSON: {e}"))?;
            match policy.decide(&req, &cwd) {
                Some((decision, idx)) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "decision": decision,
                            "rule_index": idx,
                        }))
                        .unwrap_or_default()
                    );
                }
                None => println!("null"),
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use acc_core::policy::Decision;

    #[test]
    fn loads_rules_from_a_policy_or_an_array_before_the_arguments() {
        let path = std::env::temp_dir().join(crate::host::new_session_id("acc-cli-rules"));
        let file = path.to_str().unwrap();
        let arg = [r#"{"decision":"allow","tool":"read"}"#.to_owned()];
        for text in [
            r#"{"rules":[{"decision":"deny","tool":"shell"}]}"#,
            r#"[{"decision":"deny","tool":"shell"}]"#,
        ] {
            std::fs::write(&path, text).unwrap();
            let rules = load_rules(&arg, Some(file)).unwrap();
            let got: Vec<_> = rules.iter().map(|r| (r.decision, r.tool.as_deref())).collect();
            assert_eq!(
                got,
                [(Decision::Deny, Some("shell")), (Decision::Allow, Some("read"))]
            );
        }
        std::fs::write(&path, "{}").unwrap();
        assert!(load_rules(&[], Some(file)).unwrap_err().contains(file));
        std::fs::remove_file(&path).unwrap();

        assert!(load_rules(&[], Some(file)).is_err());
        assert!(load_rules(&["nope".into()], None).is_err());
        assert_eq!(load_rules(&[], None), Ok(Vec::new()));
    }
}
