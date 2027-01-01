//! `acc ssh`: ed25519 keygen and POSIX script execution on a host.

use std::io::Write as _;
use std::process::ExitCode;

use clap::{Args, Subcommand};

use crate::host::{HostArgs, Target};

#[derive(Debug, Clone, Args)]
pub struct SshArgs {
    #[command(subcommand)]
    pub command: SshCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SshCmd {
    /// Generate an ed25519 SSH key pair (`acc_ssh::generate_key`).
    Keygen {
        #[arg(long, default_value = "acc")]
        comment: String,
        /// Write OpenSSH private key to this file (else prints JSON).
        #[arg(long)]
        out_private: Option<String>,
        /// Write `authorized_keys` public key line to this file.
        #[arg(long)]
        out_public: Option<String>,
    },
    /// Execute a POSIX shell script on the local or remote host.
    Exec {
        script: String,
        #[command(flatten)]
        host: HostArgs,
    },
}

/// Writes `bytes` to a file only its owner can read, from before the first
/// byte is in it.
fn write_private(path: &str, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // `mode` applies only to a file it creates.
    #[cfg(unix)]
    if file.metadata()?.is_file() {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)
}

pub fn run_ssh(args: SshArgs) -> Result<ExitCode, String> {
    match args.command {
        SshCmd::Keygen {
            comment,
            out_private,
            out_public,
        } => {
            let pair = acc_ssh::generate_key(&comment).map_err(|e| e.to_string())?;
            if out_private.is_none() && out_public.is_none() {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "public_key": pair.public_key,
                        "private_key": pair.private_key,
                    }))
                    .unwrap_or_default()
                );
                return Ok(ExitCode::SUCCESS);
            }
            if let Some(p) = out_private {
                write_private(&p, pair.private_key.as_bytes()).map_err(|e| format!("write {p}: {e}"))?;
                eprintln!("wrote private key to {p}");
            }
            if let Some(p) = out_public {
                std::fs::write(&p, format!("{}\n", pair.public_key))
                    .map_err(|e| format!("write {p}: {e}"))?;
                eprintln!("wrote public key to {p}");
            } else {
                println!("{}", pair.public_key);
            }
            Ok(ExitCode::SUCCESS)
        }
        SshCmd::Exec { script, host } => {
            let target = Target::connect(&host)?;
            let out = target.exec_raw(&script, b"")?;
            let _ = std::io::stdout().write_all(&out.stdout);
            let _ = std::io::stderr().write_all(&out.stderr);
            Ok(ExitCode::from(
                out.code.and_then(|c| u8::try_from(c).ok()).unwrap_or(1),
            ))
        }
    }
}
