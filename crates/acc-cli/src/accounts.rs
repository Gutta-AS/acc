//! `acc accounts`: which harnesses are signed in, signing them in and out,
//! and account profiles, on this machine or a host over SSH.

use std::process::{Command, ExitCode, Stdio};

use acc_accounts::status::{LoginState, LoginStatus, Method};
use acc_accounts::{profile, signin, status};
use acc_core::Harness;

const USAGE: &str = "\
usage:
  acc accounts [--profile NAME] [--ssh [user@]host[:port] [--identity KEY] [--insecure]]
                                        sign-in of every harness (offline; no secrets printed)
  acc accounts login <harness> [--profile NAME] [--headless]
                                        run the harness's own sign-in here (--headless: device
                                        code or URL to open elsewhere)
  acc accounts logout <harness> [--profile NAME]
  acc accounts profiles                 list account profiles (~/.acc/a/<harness>/<name>)
  acc accounts profile add|rm <harness> <name>
                                        a profile shares the default home except the login;
                                        use it with `acc run <harness> --account NAME`
";

pub fn accounts(args: &[&str]) -> Result<ExitCode, String> {
    match args {
        ["login", harness, rest @ ..] => {
            let (profile, headless) = flags(rest)?;
            let script = signin::terminal_command(crate::parse_harness(harness)?, profile, headless)
                .map_err(|e| e.to_string())?;
            interactive(&script)
        }
        ["logout", harness, rest @ ..] => {
            let (profile, _) = flags(rest)?;
            let script =
                signin::signout_script(crate::parse_harness(harness)?, profile).map_err(|e| e.to_string())?;
            interactive(&script)
        }
        ["profiles"] => {
            let list = profile::parse_list(&local(&profile::list_script())?);
            if list.is_empty() {
                println!("no account profiles");
            }
            for p in list {
                println!("{:<10} {}", crate::doctor::name(p.harness), p.name);
            }
            Ok(ExitCode::SUCCESS)
        }
        ["profile", "add", harness, name] => {
            let h = crate::parse_harness(harness)?;
            let script = profile::create_script(h, name).map_err(|e| e.to_string())?;
            let code = interactive(&script)?;
            if code == ExitCode::SUCCESS {
                println!(
                    "sign it in: acc accounts login {} --profile {name}",
                    crate::doctor::name(h)
                );
            }
            Ok(code)
        }
        ["profile", "rm", harness, name] => interactive(
            &profile::remove_script(crate::parse_harness(harness)?, name).map_err(|e| e.to_string())?,
        ),
        rest => show(rest),
    }
}

fn flags<'a>(args: &[&'a str]) -> Result<(Option<&'a str>, bool), String> {
    let mut profile = None;
    let mut headless = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match *arg {
            "--profile" => profile = Some(*it.next().ok_or("--profile needs a name")?),
            "--headless" => headless = true,
            _ => return Err(USAGE.to_owned()),
        }
    }
    Ok((profile, headless))
}

/// Runs `script` here with the terminal attached.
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

fn local(script: &str) -> Result<String, String> {
    let out = Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn show(args: &[&str]) -> Result<ExitCode, String> {
    let mut ssh = crate::remote::Options::default();
    let mut profile = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || {
            it.next()
                .map(|v| (*v).to_owned())
                .ok_or(format!("{arg} needs a value"))
        };
        match *arg {
            "--ssh" => ssh.dest = value()?,
            "--identity" => ssh.identity = Some(value()?),
            "--insecure" => ssh.insecure = true,
            "--profile" => profile = Some(value()?),
            _ => return Err(USAGE.to_owned()),
        }
    }
    let script = status::status_script(profile.as_deref());
    let out = if ssh.dest.is_empty() {
        local(&script)?
    } else {
        crate::remote::Remote::connect(&ssh)?.exec(&script)?
    };
    let all = status::parse(&out);
    if all.is_empty() {
        println!("nothing to report (no harness has that profile)");
    }
    for s in &all {
        println!("{}", row(s));
    }
    Ok(ExitCode::SUCCESS)
}

/// The mark and the short state shown for a sign-in.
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
        crate::doctor::name(s.harness),
        details.join(" · ")
    )
}

/// Sign-in of every harness here, for `acc doctor`.
pub fn local_status() -> Vec<LoginStatus> {
    local(&status::status_script(None))
        .map(|out| status::parse(&out))
        .unwrap_or_default()
}

pub fn find(all: &[LoginStatus], h: Harness) -> Option<&LoginStatus> {
    all.iter().find(|s| s.harness == h)
}
