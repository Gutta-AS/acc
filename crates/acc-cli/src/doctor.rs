//! `acc doctor` and `acc harnesses`: probe installed harnesses, version
//! compatibility, sign-in status (`acc-accounts`), and sandbox support on the
//! local machine or over `--ssh`.

use std::process::ExitCode;

use acc_accounts::status::LoginStatus;
use acc_core::Harness;
use acc_core::harness::{Availability, Compat, parse_probe, probe_script};
use acc_core::sandbox::Applied;
use clap::Args;
use serde::Serialize;

use crate::accounts::{find as find_login, host_status, state_text};
use crate::host::{HostArgs, Target, short_name, tui_command};

#[derive(Debug, Clone, Args)]
pub struct DoctorArgs {
    /// Emit JSON output.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub host: HostArgs,
}

#[derive(Debug, Clone, Args)]
pub struct HarnessesArgs {
    /// Emit JSON output.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub host: HostArgs,
}

/// Compatibility note suffix for human-readable output.
pub fn compat_note(h: Harness, version: &str) -> String {
    let (min, max) = h.tested_versions_for(version);
    match h.compat(version) {
        Compat::Tested => String::new(),
        Compat::Newer => format!(" (newer than tested: {min} to {max})"),
        Compat::Older => format!(" (older than tested: {min} to {max}; may not start)"),
        Compat::Unknown => format!(" (unknown version; tested {min} to {max})"),
    }
}

/// Probes available harnesses on `target` using `acc_core::harness::probe_script`.
pub fn probe_harnesses(target: &Target) -> Result<Vec<Availability>, String> {
    let out = target.exec_ok(&probe_script(), b"")?;
    Ok(parse_probe(&out.stdout_str()))
}

#[derive(Serialize)]
struct DoctorReport {
    host: String,
    harnesses: Vec<HarnessReport>,
    sandbox: Option<acc_core::sandbox::Support>,
}

#[derive(Serialize)]
struct HarnessReport {
    harness: Harness,
    id: &'static str,
    name: &'static str,
    program: String,
    protocol: acc_core::harness::Protocol,
    native_acp: bool,
    installed: bool,
    path: Option<String>,
    version: Option<String>,
    tested_min: &'static str,
    tested_max: &'static str,
    compat: Option<Compat>,
    login: Option<LoginStatus>,
    tui_command: String,
}

fn build_harness_reports(found: &[Availability], logins: &[LoginStatus]) -> Vec<HarnessReport> {
    Harness::ALL
        .into_iter()
        .map(|h| {
            let av = found.iter().find(|a| a.harness == h);
            let ver = av.and_then(|a| a.version.as_deref());
            let (min, max) = ver.map_or_else(|| h.tested_versions(), |v| h.tested_versions_for(v));
            let program = av
                .and_then(|a| a.path.rsplit('/').next())
                .map_or_else(|| h.program().to_owned(), str::to_owned);
            HarnessReport {
                harness: h,
                id: h.id(),
                name: h.display_name(),
                program,
                protocol: h.preferred_protocol(),
                native_acp: h.native_acp(),
                installed: av.is_some(),
                path: av.map(|a| a.path.clone()),
                version: av.and_then(|a| a.version.clone()),
                tested_min: min,
                tested_max: max,
                compat: av.map(|a| a.compat),
                login: find_login(logins, h).cloned(),
                tui_command: tui_command(h, "."),
            }
        })
        .collect()
}

pub fn doctor(args: DoctorArgs) -> Result<ExitCode, String> {
    let target = Target::connect(&args.host)?;
    let found = probe_harnesses(&target)?;
    let logins = host_status(&target, None);
    let sandbox = target.block_on(target.host().probe_sandbox()).ok();

    if args.json {
        let report = DoctorReport {
            host: args.host.display_dest(),
            harnesses: build_harness_reports(&found, &logins),
            sandbox,
        };
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
        return Ok(ExitCode::SUCCESS);
    }

    println!("host: {}", args.host.display_dest());
    println!("harnesses");
    for h in Harness::ALL {
        let login = find_login(&logins, h).map_or_else(String::new, |s| {
            let (mark, state) = state_text(s);
            let state = state.split(':').next().unwrap_or_default();
            format!("{mark} {state:<11}")
        });
        match found.iter().find(|a| a.harness == h) {
            Some(av) => {
                let v = av.version.as_deref().unwrap_or("(no version)");
                let prog = av.path.rsplit('/').next().unwrap_or(h.program());
                let note = av
                    .version
                    .as_deref()
                    .map(|ver| compat_note(h, ver))
                    .unwrap_or_default();
                println!(
                    "  ✓ {:<11} {:<12} {v:<32} {login:<13} try: acc run {}{note}",
                    short_name(h),
                    prog,
                    short_name(h),
                );
            }
            None => println!(
                "  · {:<11} {:<12} not found",
                short_name(h),
                h.programs().join("/")
            ),
        }
    }
    println!("sandbox");
    match sandbox.map(|s| s.applied) {
        Some(Applied::Seatbelt) => println!("  ✓ Seatbelt (sandbox-exec)  try: acc run claude --sandbox"),
        Some(Applied::Bwrap) => println!("  ✓ bubblewrap               try: acc run claude --sandbox"),
        Some(Applied::None { reason }) => {
            println!("  · unavailable: {reason}; --sandbox runs harnesses unconfined");
        }
        None => println!("  · couldn't check"),
    }
    Ok(ExitCode::SUCCESS)
}

pub fn harnesses(args: HarnessesArgs) -> Result<ExitCode, String> {
    let target = Target::connect(&args.host)?;
    let found = probe_harnesses(&target)?;
    if args.json {
        let reports = build_harness_reports(&found, &[]);
        println!("{}", serde_json::to_string_pretty(&reports).unwrap_or_default());
        return Ok(ExitCode::SUCCESS);
    }
    for h in Harness::ALL {
        match found.iter().find(|a| a.harness == h) {
            Some(av) => {
                let v = av.version.as_deref().unwrap_or("(version unknown)");
                let prog = av.path.rsplit('/').next().unwrap_or(h.program());
                let note = av
                    .version
                    .as_deref()
                    .map(|ver| compat_note(h, ver))
                    .unwrap_or_default();
                println!("{:<12} {:<12} {v}{note}", h.id(), prog);
            }
            None => println!("{:<12} {:<12} (not found)", h.id(), h.programs().join("/")),
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_every_harness_installed_or_not() {
        let found = [Availability {
            harness: Harness::Cursor,
            path: "/opt/bin/cursor-agent".into(),
            version: None,
            compat: Compat::Unknown,
        }];
        let reports = build_harness_reports(&found, &[]);
        assert_eq!(reports.len(), Harness::ALL.len());
        for r in &reports {
            let cursor = r.harness == Harness::Cursor;
            assert_eq!(r.installed, cursor);
            assert_eq!(r.compat, cursor.then_some(Compat::Unknown));
            // The program that was found, not the harness's default one.
            let program = if cursor {
                "cursor-agent"
            } else {
                r.harness.program()
            };
            assert_eq!(r.program, program);
        }
    }

    #[test]
    fn compat_note_is_silent_only_for_tested_versions() {
        let (min, max) = Harness::Codex.tested_versions();
        assert_eq!(compat_note(Harness::Codex, max), "");
        let old = compat_note(Harness::Codex, "0.0.1");
        assert!(old.contains("older than tested") && old.contains(min), "{old}");
        let new = compat_note(Harness::Codex, "999.0.0");
        assert!(new.contains("newer than tested") && new.contains(max), "{new}");
        assert!(compat_note(Harness::Codex, "dev").contains("unknown version"));
    }
}
