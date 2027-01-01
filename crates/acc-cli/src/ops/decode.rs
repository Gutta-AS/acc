//! `acc decode`: decode raw harness wire output from stdin into ACC Events or a Transcript.

use std::io::{Read as _, Write as _};
use std::process::ExitCode;

use acc_core::Harness;
use acc_core::acp::{AcpConfig, AcpDriver, Start};
use acc_core::claude::{ClaudeConfig, ClaudeDriver};
use acc_core::codex::{CodexConfig, CodexDriver};
use acc_core::driver::Driver;
use acc_core::pi::PiDriver;
use acc_core::transcript::Transcript;
use clap::Args;

use crate::host::parse_harness;

#[derive(Debug, Clone, Args)]
pub struct DecodeArgs {
    /// Harness or protocol to decode (`claude`, `codex`, `pi`, `cursor`, `copilot`, `opencode`, `agy`, `vibe`, `acp`).
    pub harness: String,
    /// Working directory context for ACP decoding.
    #[arg(long, default_value = "/")]
    pub cwd: String,
    /// Emit folded `Transcript` JSON at EOF instead of streaming `Event` NDJSON.
    #[arg(long)]
    pub transcript: bool,
    /// Exit non-zero if any `Event::Unrecognized` is decoded.
    #[arg(long)]
    pub fail_on_unrecognized: bool,
}

pub fn run_decode(args: DecodeArgs) -> Result<ExitCode, String> {
    let mut driver: Box<dyn Driver> = match args.harness.to_ascii_lowercase().as_str() {
        "acp" => Box::new(AcpDriver::new(
            Harness::Opencode,
            AcpConfig::new(&args.cwd, Start::Attach),
        )),
        other => match parse_harness(other)? {
            Harness::Claude => Box::new(ClaudeDriver::new(ClaudeConfig::default())),
            Harness::Codex => Box::new(CodexDriver::new(CodexConfig::default())),
            Harness::Pi => Box::new(PiDriver::new()),
            h @ (Harness::Cursor
            | Harness::Copilot
            | Harness::Opencode
            | Harness::Antigravity
            | Harness::Vibe) => Box::new(AcpDriver::new(h, AcpConfig::new(&args.cwd, Start::Attach))),
        },
    };
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let mut buf = [0u8; 65536];
    let mut transcript = Transcript::new();
    let mut unrecognized = 0usize;
    loop {
        let n = stdin.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        for ev in driver.on_output(&buf[..n]) {
            if matches!(ev, acc_core::Event::Unrecognized { .. }) {
                unrecognized += 1;
            }
            if args.transcript {
                let _ = transcript.apply(&ev);
            } else {
                let line = serde_json::to_string(&ev).unwrap_or_default();
                writeln!(stdout, "{line}").map_err(|e| e.to_string())?;
            }
        }
    }
    if args.transcript {
        writeln!(
            stdout,
            "{}",
            serde_json::to_string_pretty(&transcript).unwrap_or_default()
        )
        .map_err(|e| e.to_string())?;
    }
    if args.fail_on_unrecognized && unrecognized > 0 {
        eprintln!("acc: decoded {unrecognized} unrecognized event(s)");
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}
