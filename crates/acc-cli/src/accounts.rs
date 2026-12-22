//! `acc accounts`: which harnesses are signed in, signing them in and out,
//! and account profiles, on this machine or a host over SSH.

use std::process::{Command, ExitCode};

use acc_accounts::status::{LoginState, LoginStatus, Method};
use acc_accounts::{profile, signin, status};
use acc_core::Harness;
use clap::{Args, Subcommand};

use crate::host::{HostArgs, Target, parse_harness, short_name};

#[derive(Debug, Clone, Args)]
pub struct AccountsArgs {
    /// Show sign-in status for a named account profile.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// Emit JSON output.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub host: HostArgs,
    #[command(subcommand)]
    pub command: Option<AccountsCmd>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum AccountsCmd {
    /// Run a harness's interactive sign-in flow locally.
    Login {
        harness: String,
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Headless sign-in (device code or URL to open elsewhere).
        #[arg(long)]
        headless: bool,
    },
    /// Sign out of a harness locally or on a profile.
    Logout {
        harness: String,
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
    },
    /// List account profiles (`~/.acc/a/<harness>/<name>`).
    Profiles {
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Manage account profiles (`add` / `rm`).
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum ProfileAction {
    /// Create an account profile that shares the default home except login.
    Add {
        harness: String,
        name: String,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Remove an account profile.
    Rm {
        harness: String,
        name: String,
        #[command(flatten)]
        host: HostArgs,
    },
}

pub fn run(args: AccountsArgs) -> Result<ExitCode, String> {
    match args.command {
        Some(AccountsCmd::Login {
            harness,
            profile,
            headless,
        }) => {
            let h = parse_harness(&harness)?;
            let script =
                signin::terminal_command(h, profile.as_deref(), headless).map_err(|e| e.to_string())?;
            interactive(&script)
        }
        Some(AccountsCmd::Logout { harness, profile }) => {
            let h = parse_harness(&harness)?;
            let script = signin::signout_script(h, profile.as_deref()).map_err(|e| e.to_string())?;
            interactive(&script)
        }
        Some(AccountsCmd::Profiles { json, host }) => {
            let target = Target::connect(&host)?;
            let out = target.exec_ok(&profile::list_script(), b"")?;
            let list = profile::parse_list(&out.stdout_str());
            if json {
                println!("{}", serde_json::to_string_pretty(&list).unwrap_or_default());
                return Ok(ExitCode::SUCCESS);
            }
            if list.is_empty() {
                println!("no account profiles");
            }
            for p in list {
                println!("{:<12} {}", short_name(p.harness), p.name);
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(AccountsCmd::Profile { action }) => match action {
            ProfileAction::Add { harness, name, host } => {
                let h = parse_harness(&harness)?;
                let script = profile::create_script(h, &name).map_err(|e| e.to_string())?;
                let target = Target::connect(&host)?;
                target.exec_ok(&script, b"")?;
                println!(
                    "sign it in: acc accounts login {} --profile {name}",
                    short_name(h)
                );
                Ok(ExitCode::SUCCESS)
            }
            ProfileAction::Rm { harness, name, host } => {
                let h = parse_harness(&harness)?;
                let script = profile::remove_script(h, &name).map_err(|e| e.to_string())?;
                let target = Target::connect(&host)?;
                target.exec_ok(&script, b"")?;
                println!("removed profile {name} for {}", short_name(h));
                Ok(ExitCode::SUCCESS)
            }
        },
        None => {
            let target = Target::connect(&args.host)?;
            let all = host_status(&target, args.profile.as_deref());
            if args.json {
                println!("{}", serde_json::to_string_pretty(&all).unwrap_or_default());
                return Ok(ExitCode::SUCCESS);
            }
            if all.is_empty() {
                println!("nothing to report (no harness has that profile)");
            }
            for s in &all {
                println!("{}", row(s));
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Runs `script` locally with the user's terminal attached (for interactive login).
fn interactive(script: &str) -> Result<ExitCode, String> {
    let status = Command::new("sh")
        .arg("-c")
        .arg(script)
        .status()
        .map_err(|e| e.to_string())?;
    Ok(match status.code() {
        Some(0) => ExitCode::SUCCESS,
        Some(c) => ExitCode::from(u8::try_from(c).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}

/// Sign-in status of every harness on `target` (local or SSH).
pub fn host_status(target: &Target, profile: Option<&str>) -> Vec<LoginStatus> {
    let script = status::status_script(profile);
    target
        .exec_ok(&script, b"")
        .map(|o| status::parse(&o.stdout_str()))
        .unwrap_or_default()
}

pub fn state_text(s: &LoginStatus) -> (char, String) {
    match &s.state {
        LoginState::SignedIn => ('✓', "signed in".to_owned()),
        LoginState::SignedOut => ('✗', "signed out".to_owned()),
        LoginState::Unknown { reason } => ('?', format!("unknown: {reason}")),
        LoginState::NotInstalled => ('·', "not installed".to_owned()),
    }
}

fn row(s: &LoginStatus) -> String {
    let (mark, state) = state_text(s);
    let mut details: Vec<String> = Vec::new();
    if let Some(m) = &s.method {
        details.push(match m {
            Method::Subscription => "subscription".to_owned(),
            Method::ApiKey => "API key".to_owned(),
            Method::Env => "environment".to_owned(),
            Method::Cloud => "cloud".to_owned(),
            Method::Other(o) => o.clone(),
        });
    }
    details.extend(s.identity.clone());
    details.extend(s.organization.clone());
    details.extend(s.plan.as_ref().map(|p| format!("plan {p}")));
    details.extend(s.provider.as_ref().map(|p| format!("provider {p}")));
    if !s.env_keys.is_empty() {
        details.push(format!("env {}", s.env_keys.join(",")));
    }
    if s.state == LoginState::SignedIn && s.source == status::Source::Files {
        details.push("from files".to_owned());
    }
    format!(
        "  {mark} {:<11} {state:<12}  {}",
        short_name(s.harness),
        details.join(" · ")
    )
}

pub fn find(all: &[LoginStatus], h: Harness) -> Option<&LoginStatus> {
    all.iter().find(|s| s.harness == h)
}
