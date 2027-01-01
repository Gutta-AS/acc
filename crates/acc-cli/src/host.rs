//! Shared host transport (local via `Host::local()` or remote via SSH),
//! plus common parsing and time helpers used across all CLI subcommands.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use acc_core::Harness;
use acc_core::exec::Exec;
use acc_ssh::{AgentSocket, Auth, Host, HostKeyCheck, Output, Proxy, SshConfig};
use clap::Args;
use tokio::runtime::Runtime;

/// Harness / auth environment variables forwarded to `Host::local_keeping`
/// when running locally so API keys, XDG config dirs, and ssh-agent keep
/// working, while `CLAUDE_CODE_SESSION_ID` stays stripped.
const LOCAL_KEEP_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CONFIG_DIR",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "CODEX_HOME",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "MISTRAL_API_KEY",
    "VIBE_HOME",
    "OPENROUTER_API_KEY",
    "CURSOR_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "COPILOT_GITHUB_TOKEN",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "SSH_AUTH_SOCK",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// Common target-host options accepted by every host-operating subcommand.
/// When `--ssh` is omitted, commands run on this machine via `Host::local()`.
#[derive(Debug, Clone, Default, Args)]
pub struct HostArgs {
    /// Run on a remote host over SSH (`[user@]host[:port]`). Omit for local host.
    #[arg(long, value_name = "DEST")]
    pub ssh: Option<String>,
    /// Private key file for SSH auth (overrides ssh-agent / ~/.ssh default).
    #[arg(long, value_name = "KEY")]
    pub identity: Option<String>,
    /// Accept any SSH host key instead of checking ~/.ssh/known_hosts.
    #[arg(long)]
    pub insecure: bool,
    /// Pin expected SSH host key SHA-256 fingerprint(s) (`SHA256:...`).
    #[arg(long, value_name = "SHA256")]
    pub fingerprint: Vec<String>,
    /// Dial SSH through a SOCKS5 proxy (`host:port`).
    #[arg(long, value_name = "HOST:PORT")]
    pub proxy: Option<String>,
    /// Resolve SSH target DNS locally instead of on the SOCKS5 proxy.
    #[arg(long)]
    pub proxy_local_dns: bool,
    /// Extra local environment variable names to keep when running locally.
    #[arg(long = "keep-env", value_name = "VAR")]
    pub keep_env: Vec<String>,
}

impl HostArgs {
    pub fn is_remote(&self) -> bool {
        self.ssh.is_some()
    }

    pub fn display_dest(&self) -> String {
        self.ssh.clone().unwrap_or_else(|| "localhost".to_owned())
    }
}

/// Connected host plus its tokio runtime.
#[derive(Debug)]
pub struct Target {
    rt: Runtime,
    host: Arc<Host>,
    remote: Option<String>,
}

impl Target {
    pub fn connect(args: &HostArgs) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let Some(dest) = args.ssh.as_deref() else {
            let mut keep: Vec<String> = LOCAL_KEEP_ENV.iter().map(|s| (*s).to_owned()).collect();
            keep.extend(args.keep_env.iter().cloned());
            let host = Arc::new(Host::local_keeping(keep));
            return Ok(Self {
                rt,
                host,
                remote: None,
            });
        };

        let (user, rest) = match dest.split_once('@') {
            Some((u, r)) => (u.to_owned(), r),
            None => (
                std::env::var("USER")
                    .or_else(|_| std::env::var("USERNAME"))
                    .map_err(|_| "no user given and $USER is unset")?,
                dest,
            ),
        };
        let (host_name, port) = match rest.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h, p.parse().map_err(|_| format!("invalid port {p:?}"))?),
            _ => (rest, 22),
        };
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let auth = ssh_auth(args.identity.as_deref(), &home)?;
        let check = if !args.fingerprint.is_empty() {
            HostKeyCheck::Fingerprints(args.fingerprint.clone())
        } else if args.insecure {
            HostKeyCheck::AcceptAny
        } else {
            HostKeyCheck::KnownHosts(home.join(".ssh/known_hosts"))
        };
        let mut config = SshConfig::new(host_name, user, auth, check);
        config.port = port;
        if let Some(addr) = &args.proxy {
            let addr = addr.strip_prefix("socks5://").unwrap_or(addr).to_owned();
            config.proxy = Some(Proxy::Socks5 {
                addr,
                remote_dns: !args.proxy_local_dns,
            });
        }
        let host = Arc::new(Host::new(config));
        rt.block_on(host.connect()).map_err(|e| match e {
            acc_ssh::Error::HostKey { fingerprint } => format!(
                "{dest} is not in ~/.ssh/known_hosts (its key is {fingerprint}); \
                 connect once with ssh, pass --fingerprint {fingerprint}, or pass --insecure"
            ),
            e => format!("{dest}: {e}"),
        })?;
        if args.insecure && args.fingerprint.is_empty() {
            eprintln!(
                "acc: host key {} (not verified)",
                host.host_key_fingerprint().unwrap_or_default()
            );
        }
        Ok(Self {
            rt,
            host,
            remote: Some(dest.to_owned()),
        })
    }

    pub fn host(&self) -> &Arc<Host> {
        &self.host
    }

    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    pub fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        self.rt.block_on(fut)
    }

    /// Runs a POSIX script on the host with optional stdin, returning raw `Output`.
    #[allow(dead_code)]
    pub fn exec_raw(&self, script: &str, stdin: &[u8]) -> Result<Output, String> {
        self.block_on(self.host.exec(script, stdin))
            .map_err(|e| e.to_string())
    }

    /// Runs a POSIX script and requires exit code 0.
    pub fn exec_ok(&self, script: &str, stdin: &[u8]) -> Result<Output, String> {
        self.block_on(self.host.exec(script, stdin))
            .and_then(Output::ok)
            .map_err(|e| e.to_string())
    }

    /// Runs an `acc_core::Exec` and requires exit code 0.
    #[allow(dead_code)]
    pub fn run_exec(&self, exec: &Exec) -> Result<Output, String> {
        self.exec_ok(&exec.script, &exec.stdin)
    }

    /// Resolves `cwd` to an absolute path on the target host.
    pub fn resolve_cwd(&self, cwd: &str) -> Result<String, String> {
        if !self.is_remote() {
            let expanded = if let Some(rest) = cwd.strip_prefix("~/") {
                let home = std::env::var("HOME").map_err(|_| "$HOME is unset")?;
                format!("{home}/{rest}")
            } else if cwd == "~" {
                std::env::var("HOME").map_err(|_| "$HOME is unset")?
            } else {
                cwd.to_owned()
            };
            return std::fs::canonicalize(&expanded)
                .map_err(|e| format!("{cwd}: {e}"))
                .map(|p| p.to_string_lossy().into_owned());
        }
        let script = format!("cd {} && pwd -P", acc_core::detached::quote_path(cwd));
        let out = self
            .exec_ok(&script, b"")
            .map_err(|e| format!("{cwd} on the host: {e}"))?;
        Ok(out.stdout_str().trim_end().to_owned())
    }
}

fn ssh_auth(identity: Option<&str>, home: &std::path::Path) -> Result<Auth, String> {
    if let Ok(p) = std::env::var("ACC_SSH_PASSWORD") {
        return Ok(Auth::Password(p));
    }
    if identity.is_none() && std::env::var_os("SSH_AUTH_SOCK").is_some() {
        return Ok(Auth::Agent(AgentSocket::Env));
    }
    let passphrase = std::env::var("ACC_SSH_PASSPHRASE").ok();
    let candidates: Vec<PathBuf> = match identity {
        Some(p) => vec![PathBuf::from(p)],
        None => ["id_ed25519", "id_ecdsa", "id_rsa"]
            .iter()
            .map(|n| home.join(".ssh").join(n))
            .filter(|p| p.exists())
            .collect(),
    };
    let path = candidates
        .first()
        .ok_or("no ssh-agent and no key in ~/.ssh (pass --identity, or set ACC_SSH_PASSWORD)")?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Auth::key(&text, passphrase.as_deref()).map_err(|e| {
        format!(
            "{}: {e} (encrypted keys need ACC_SSH_PASSPHRASE, or add the key to ssh-agent)",
            path.display()
        )
    })
}

/// Parses a harness name by id (`claude-code`, `cursor-agent`), program
/// (`claude`, `agent`, `build`, `agy`), or short variant name (`claude`, `cursor`, `antigravity`).
pub fn parse_harness(s: &str) -> Result<Harness, String> {
    let norm = s.trim();
    Harness::ALL
        .into_iter()
        .find(|h| {
            h.id().eq_ignore_ascii_case(norm)
                || h.programs().iter().any(|p| p.eq_ignore_ascii_case(norm))
                || format!("{h:?}").eq_ignore_ascii_case(norm)
        })
        .ok_or_else(|| {
            let names: Vec<_> = Harness::ALL.iter().map(|h| short_name(*h)).collect();
            format!("unknown harness {s:?} (expected one of: {})", names.join(", "))
        })
}

/// Short canonical CLI name for a harness (`claude`, `codex`, `cursor`, `copilot`, `pi`, `opencode`, `antigravity`, `vibe`).
pub fn short_name(h: Harness) -> String {
    format!("{h:?}").to_lowercase()
}

/// Shell command line to open `harness`'s native TUI in `cwd`.
pub fn tui_command(h: Harness, cwd: &str) -> String {
    format!(
        "cd {} && exec {}",
        acc_core::shell::quote(cwd),
        acc_core::shell::quote(h.program())
    )
}

/// Unique ACC-compatible session id (`[A-Za-z0-9_-]{1,64}`).
pub fn new_session_id(prefix: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "{prefix}-{:x}-{:x}-{n:x}",
        nanos & 0xffff_ffff_ffff,
        std::process::id()
    )
}

/// Current epoch time in milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Reads an image file from disk into an `acc_core::command::Attachment`.
pub fn read_image_attachment(path: &str) -> Result<acc_core::command::Attachment, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read image {path}: {e}"))?;
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    let media_type = match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
        _ if bytes.starts_with(&[0xff, 0xd8, 0xff]) => "image/jpeg",
        _ if bytes.starts_with(b"GIF8") => "image/gif",
        _ if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" => "image/webp",
        _ => return Err(format!("could not determine image media type for {path}")),
    };
    let att = acc_core::command::Attachment::from_bytes(media_type, &bytes);
    acc_core::command::validate_attachments(std::slice::from_ref(&att)).map_err(|e| e.to_string())?;
    Ok(att)
}

/// Parses `KEY=VAL` strings.
pub fn parse_kv(s: &str) -> Result<(String, String), String> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| format!("expected KEY=VALUE, got {s:?}"))?;
    if k.is_empty() {
        return Err(format!("empty key in {s:?}"));
    }
    Ok((k.to_owned(), v.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_harness_spelling() {
        for h in Harness::ALL {
            assert_eq!(parse_harness(&short_name(h)), Ok(h));
            assert_eq!(parse_harness(h.id()), Ok(h));
            for p in h.programs() {
                assert_eq!(parse_harness(p), Ok(h), "{p}");
            }
        }
        assert_eq!(parse_harness(" CLAUDE "), Ok(Harness::Claude));

        let err = parse_harness("emacs").unwrap_err();
        assert!(
            err.contains("\"emacs\"") && err.contains("claude, codex"),
            "{err}"
        );
        assert!(parse_harness("").is_err());
    }

    #[test]
    fn splits_key_values_at_the_first_equals() {
        assert_eq!(parse_kv("A=b=c"), Ok(("A".into(), "b=c".into())));
        assert_eq!(parse_kv("A="), Ok(("A".into(), String::new())));
        assert!(parse_kv("A").is_err());
        assert!(parse_kv("=b").is_err());
    }

    #[test]
    fn session_ids_are_valid_and_unique() {
        let ids: Vec<_> = (0..100).map(|_| new_session_id("s")).collect();
        for id in &ids {
            assert!(acc_core::detached::SessionDir::new(id).is_some(), "{id}");
        }
        let distinct: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(distinct.len(), ids.len());
    }

    #[test]
    fn image_type_comes_from_the_extension_then_the_bytes() {
        let dir = std::env::temp_dir().join(new_session_id("acc-cli-img"));
        std::fs::create_dir_all(&dir).unwrap();
        let read = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            read_image_attachment(path.to_str().unwrap()).map(|a| a.media_type)
        };
        assert_eq!(read("a.JPG", b"x").as_deref(), Ok("image/jpeg"));
        assert_eq!(read("png", b"\x89PNG\r\n\x1a\n").as_deref(), Ok("image/png"));
        assert_eq!(read("jpeg", &[0xff, 0xd8, 0xff]).as_deref(), Ok("image/jpeg"));
        assert_eq!(read("gif", b"GIF89a").as_deref(), Ok("image/gif"));
        assert_eq!(read("webp", b"RIFF\0\0\0\0WEBP").as_deref(), Ok("image/webp"));
        // A RIFF header cut short, or holding something other than WebP.
        assert!(read("short", b"RIFF").is_err());
        assert!(read("wav", b"RIFF\0\0\0\0WAVE").is_err());
        assert!(read("empty.png", b"").is_err());
        assert!(read_image_attachment(dir.join("missing.png").to_str().unwrap()).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
