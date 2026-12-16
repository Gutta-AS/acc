//! `acc doctor`: what this machine has that ACC can drive.

use std::process::{Command, ExitCode};

use acc_core::Harness;
use acc_core::harness::Compat;
use acc_core::sandbox::{self, Applied};

/// First output line of `program arg`, if the program runs at all.
fn version(program: &str, arg: &str) -> Option<String> {
    let o = Command::new(program).arg(arg).output().ok()?;
    let text = if o.stdout.is_empty() { o.stderr } else { o.stdout };
    let line = String::from_utf8_lossy(&text).lines().next()?.trim().to_owned();
    (o.status.success() || !line.is_empty()).then_some(line)
}

/// The short name `acc` accepts for a harness (`claude`, `cursor`, ...).
pub fn name(h: Harness) -> String {
    format!("{h:?}").to_lowercase()
}

/// How `version` compares with the versions ACC was tested with, as a
/// note for the end of a line (empty when it is in the tested range).
pub fn compat_note(h: Harness, version: &str) -> String {
    let (min, max) = h.tested_versions_for(version);
    match h.compat(version) {
        Compat::Tested => String::new(),
        Compat::Newer => format!(" (newer than tested: {min} to {max})"),
        Compat::Older => format!(" (older than tested: {min} to {max}; may not start)"),
        Compat::Unknown => format!(" (unknown version; tested {min} to {max})"),
    }
}

pub fn doctor() -> ExitCode {
    println!("harnesses");
    let logins = crate::accounts::local_status();
    for h in Harness::ALL {
        // Whether it is signed in, from `acc accounts`.
        let login = crate::accounts::find(&logins, h).map_or_else(String::new, |s| {
            let (mark, state) = crate::accounts::state_text(s);
            // The reason is in `acc accounts`.
            let state = state.split(':').next().unwrap_or_default();
            format!("{mark} {state:<11}")
        });
        let found = h
            .programs()
            .iter()
            .find_map(|p| version(p, "--version").map(|v| (*p, v)));
        match found {
            Some((program, v)) => println!(
                "  ✓ {:<9} {:<12} {v:<32} {login:<13} try: acc run {}{}",
                name(h),
                program,
                name(h),
                compat_note(h, &v)
            ),
            None => println!("  · {:<9} {:<12} not found", name(h), h.programs().join("/")),
        }
    }
    println!("sandbox");
    let probe = Command::new("sh").arg("-c").arg(sandbox::probe_script()).output();
    let support = probe
        .ok()
        .and_then(|o| sandbox::parse_probe(&String::from_utf8_lossy(&o.stdout)));
    match support.map(|s| s.applied) {
        Some(Applied::Seatbelt) => println!("  ✓ Seatbelt (sandbox-exec)  try: acc run claude --sandbox"),
        Some(Applied::Bwrap) => println!("  ✓ bubblewrap               try: acc run claude --sandbox"),
        Some(Applied::None { reason }) => {
            println!("  · unavailable: {reason}; --sandbox runs harnesses unconfined");
        }
        None => println!("  · couldn't check"),
    }
    ExitCode::SUCCESS
}
