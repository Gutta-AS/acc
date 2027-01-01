//! The supported harnesses and their headless entry points.
//!
//! Scope: CLI/TUI harnesses only (no IDE integrations). See
//! `research/core-language-and-harness-survey.md` and `commands-and-options.md`.

use serde::{Deserialize, Serialize};

/// A supported agent harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Claude,
    Codex,
    Cursor,
    Copilot,
    Pi,
    Opencode,
    /// Google Antigravity CLI (`agy`).
    Antigravity,
    /// Mistral Vibe (`vibe` / `vibe-acp`).
    Vibe,
}

/// The wire protocol a driver speaks to a harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    /// Claude Code `-p --input-format stream-json --output-format stream-json`.
    ClaudeStreamJson,
    /// Codex `app-server` JSON-RPC 2.0 over stdio.
    CodexAppServer,
    /// Agent Client Protocol (JSON-RPC 2.0 over stdio).
    Acp,
    /// pi `--mode rpc` NDJSON commands and events.
    PiRpc,
}

impl Protocol {
    /// Whether the harness's stderr is appended to its log too, not only to
    /// the session's `err` file, so the driver sees it. Only for protocols
    /// whose stdout is strictly one JSON value per line, so a driver can
    /// tell the two apart: pi reports diagnostics (a model it could not
    /// restore, an extension that failed to load) only on stderr.
    pub fn stderr_in_log(self) -> bool {
        matches!(self, Protocol::PiRpc)
    }
}

/// How to start a harness headless. Paths and flags are resolved on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub program: String,
    pub args: Vec<String>,
    /// Extra environment, e.g. `PI_PROGRAM_STATUS=1`. A value starting
    /// with `~/` is expanded against the host's `$HOME`.
    pub env: Vec<(String, String)>,
    pub protocol: Protocol,
    /// Run confined by these rules (see [`crate::sandbox`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::sandbox::Rules>,
}

/// How to start a harness other than plainly: inside a wrapper (a `bwrap`
/// sandbox, `env`, `nice`, ...), from another executable, with extra flags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launcher {
    /// The wrapper's argv up to the harness, e.g. `bwrap ... --`.
    #[serde(default)]
    pub prefix: Vec<String>,
    /// The harness executable as the wrapper ran it (inside a sandbox the
    /// path can differ from the host's).
    #[serde(default)]
    pub program: Option<String>,
    /// Flags added after the harness's own (never resume flags).
    #[serde(default)]
    pub args: Vec<String>,
}

impl Launcher {
    /// Runs `spec` through this launcher: prefix, then the program, the
    /// harness arguments and the extra flags.
    pub fn wrap(&self, mut spec: LaunchSpec) -> LaunchSpec {
        if let Some(program) = &self.program {
            spec.program = program.clone();
        }
        spec.args.extend(self.args.iter().cloned());
        if let Some((first, rest)) = self.prefix.split_first() {
            let inner = std::mem::replace(&mut spec.program, first.clone());
            let mut args = rest.to_vec();
            args.push(inner);
            args.append(&mut spec.args);
            spec.args = args;
        }
        spec
    }

    /// The wrapper's program name, e.g. `bwrap`, when there is one.
    pub fn wrapper(&self) -> Option<&str> {
        self.prefix.first().map(|p| p.rsplit('/').next().unwrap_or(p))
    }
}

impl Harness {
    pub const ALL: [Harness; 8] = [
        Harness::Claude,
        Harness::Codex,
        Harness::Cursor,
        Harness::Copilot,
        Harness::Pi,
        Harness::Opencode,
        Harness::Antigravity,
        Harness::Vibe,
    ];

    /// Executable name looked up on the host's `PATH` (via the login shell).
    pub fn program(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Cursor => "agent",
            Harness::Copilot => "copilot",
            Harness::Pi => "pi",
            Harness::Opencode => "opencode",
            Harness::Antigravity => "agy",
            Harness::Vibe => "vibe",
        }
    }

    /// Every executable name the harness can be installed as, in the order
    /// [`probe_script`] looks for them; the first is [`Harness::program`].
    /// Grok Build 2.x replaced Cursor's `agent` CLI: its installer links
    /// `agent` and `grok` (and `cursor-agent` where that name is free), a
    /// legacy Cursor install has `agent` and `cursor-agent`.
    pub fn programs(self) -> &'static [&'static str] {
        match self {
            Harness::Cursor => &["agent", "cursor-agent", "grok"],
            Harness::Claude => &["claude"],
            Harness::Codex => &["codex"],
            Harness::Copilot => &["copilot"],
            Harness::Pi => &["pi"],
            Harness::Opencode => &["opencode"],
            Harness::Antigravity => &["agy"],
            Harness::Vibe => &["vibe", "vibe-acp"],
        }
    }

    /// Short canonical lowercase slug (`claude`, `codex`, `cursor`, `copilot`,
    /// `pi`, `opencode`, `antigravity`, `vibe`), matching serde serialization.
    pub fn slug(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Cursor => "cursor",
            Harness::Copilot => "copilot",
            Harness::Pi => "pi",
            Harness::Opencode => "opencode",
            Harness::Antigravity => "antigravity",
            Harness::Vibe => "vibe",
        }
    }

    /// Parses a harness from its [`Harness::slug`], [`Harness::id`] (`claude-code`,
    /// `cursor-agent`), or any executable in [`Harness::programs`] (`agent`,
    /// `agy`, `grok`, `vibe-acp`), case-insensitively.
    pub fn parse(s: &str) -> Option<Self> {
        let norm = s.trim();
        if norm.is_empty() {
            return None;
        }
        Harness::ALL.into_iter().find(|h| {
            h.slug().eq_ignore_ascii_case(norm)
                || h.id().eq_ignore_ascii_case(norm)
                || h.programs().iter().any(|p| p.eq_ignore_ascii_case(norm))
        })
    }

    /// Stable id, matching the `app=` value used in OSC 7501 where one exists.
    pub fn id(self) -> &'static str {
        match self {
            Harness::Claude => "claude-code",
            Harness::Codex => "codex",
            Harness::Cursor => "cursor-agent",
            Harness::Copilot => "copilot",
            Harness::Pi => "pi",
            Harness::Opencode => "opencode",
            Harness::Antigravity => "antigravity",
            Harness::Vibe => "vibe",
        }
    }

    /// Human-readable name.
    pub fn display_name(self) -> &'static str {
        match self {
            Harness::Claude => "Claude Code",
            Harness::Codex => "Codex",
            Harness::Cursor => "Cursor Agent",
            Harness::Copilot => "Copilot CLI",
            Harness::Pi => "pi",
            Harness::Opencode => "opencode",
            Harness::Antigravity => "Antigravity CLI",
            Harness::Vibe => "Mistral Vibe",
        }
    }

    /// Whether the harness speaks ACP natively (used as the fallback driver).
    pub fn native_acp(self) -> bool {
        matches!(
            self,
            Harness::Cursor | Harness::Copilot | Harness::Opencode | Harness::Antigravity | Harness::Vibe
        )
    }

    /// The richest protocol ACC drives this harness with.
    pub fn preferred_protocol(self) -> Protocol {
        match self {
            Harness::Claude => Protocol::ClaudeStreamJson,
            Harness::Codex => Protocol::CodexAppServer,
            Harness::Cursor | Harness::Copilot | Harness::Opencode | Harness::Antigravity | Harness::Vibe => {
                Protocol::Acp
            }
            Harness::Pi => Protocol::PiRpc,
        }
    }

    /// Headless launch for a new session, or resuming `resume` when given.
    ///
    /// For ACP and app-server harnesses resume happens in-protocol
    /// (`session/load`, `thread/resume`), so the command line is the same.
    pub fn launch(self, resume: Option<&str>) -> LaunchSpec {
        let s = |v: &[&str]| v.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let (args, env) = match self {
            Harness::Claude => {
                let mut a = s(&[
                    "-p",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    // Stream text as it is generated, echo prompts so every
                    // attached client sees them, and route permission prompts
                    // to ACC as `can_use_tool` control requests.
                    "--include-partial-messages",
                    "--replay-user-messages",
                    "--permission-prompt-tool",
                    "stdio",
                    // Subagents' text and thinking too, not only their tool
                    // calls, as frames with `parent_tool_use_id` (2.1.280+).
                    "--forward-subagent-text",
                ]);
                // Authoritative idle/running/requires_action frames.
                let mut e = vec![
                    ("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS".into(), "1".into()),
                    // The exit hint names ACC's command, not `claude --resume`.
                    (
                        "CLAUDE_CODE_RESUME_HINT_COMMAND".into(),
                        "acc run claude --resume".into(),
                    ),
                ];
                if let Some(id) = resume {
                    a.extend(s(&["--resume", id]));
                    // A resumed session (a revival after a reboot or kill
                    // included) must not run a tool call a hook deferred:
                    // no client approved it and none may be watching
                    // (2.1.328+; older CLIs ignore it).
                    e.push(("CLAUDE_CODE_DISABLE_DEFERRED_TOOL_RESUME".into(), "1".into()));
                }
                (a, e)
            }
            Harness::Codex => (s(&["app-server"]), vec![]),
            Harness::Pi => {
                let mut a = s(&["--mode", "rpc"]);
                if let Some(path) = resume {
                    a.extend(s(&["--session", path]));
                }
                (a, vec![("PI_PROGRAM_STATUS".into(), "1".into())])
            }
            h @ (Harness::Cursor
            | Harness::Copilot
            | Harness::Opencode
            | Harness::Antigravity
            | Harness::Vibe) => {
                return acp_launch_spec(h, None, None, None);
            }
        };
        LaunchSpec {
            program: self.program().to_owned(),
            args,
            env,
            protocol: self.preferred_protocol(),
            sandbox: None,
        }
    }

    /// The environment variable that moves the harness's whole config
    /// directory (login included), which is how an account profile is
    /// picked ([`profile_dir`]). `None` where no such variable is known
    /// (Antigravity) or it isn't confirmed yet (opencode).
    pub fn config_dir_env(self) -> Option<&'static str> {
        match self {
            Harness::Claude => Some("CLAUDE_CONFIG_DIR"),
            Harness::Codex => Some("CODEX_HOME"),
            Harness::Cursor => Some("CURSOR_CONFIG_DIR"),
            Harness::Copilot => Some("COPILOT_HOME"),
            Harness::Pi => Some("PI_CODING_AGENT_DIR"),
            Harness::Vibe => Some("VIBE_HOME"),
            Harness::Opencode | Harness::Antigravity => None,
        }
    }

    /// Arguments that print the harness version without side effects.
    pub fn version_args(self) -> &'static [&'static str] {
        &["--version"]
    }

    /// The oldest and newest versions the driver has been run against (live
    /// or from the recordings under `tests/fixtures`). Older ones can lack a
    /// flag ACC passes (Claude before 2.1.280 rejects `--forward-subagent-text`).
    pub fn tested_versions(self) -> (&'static str, &'static str) {
        match self {
            Harness::Claude => ("2.1.280", "2.1.316"),
            Harness::Codex => ("0.128.0", "0.166.0"),
            Harness::Cursor => ("2026.10.01", "2026.10.22"),
            Harness::Copilot => ("1.0.94", "1.0.127"),
            Harness::Pi => ("0.82.1", "1.4.0"),
            Harness::Opencode => ("1.18.30", "2.2.4"),
            // agy gained `agy acp` in 1.5.0; recorded against 1.5.25 and 1.5.31.
            Harness::Antigravity => ("1.5.0", "1.5.31"),
            Harness::Vibe => ("3.2.7", "3.2.7"),
        }
    }

    /// The tested range that applies to `version` (a `--version` line):
    /// [`Harness::tested_versions`], except for a Grok Build 2.x CLI behind
    /// the Cursor harness (`grok 2.0.21 (87734434fd21, public 1.0.112)
    /// [unified]`), whose versions are not dates like the Cursor CLI's
    /// (`2026.10.01-e373342`). Grok Build 2.0.5, 2.0.13 and 2.0.21 were run
    /// up to the login check (`agent [--model m] [--yolo|--auto-review]
    /// [--sandbox disabled] acp`, `initialize`, `session/new` asking for
    /// `grok.com`); no signed-in turn has been recorded yet.
    pub fn tested_versions_for(self, version: &str) -> (&'static str, &'static str) {
        match (self, parse_version(version).as_deref()) {
            (Harness::Cursor, Some([major, ..])) if *major < 1000 => ("2.0.5", "2.0.21"),
            _ => self.tested_versions(),
        }
    }

    /// How a version line (`--version`'s first line, as [`parse_probe`]
    /// reads it) compares with [`Harness::tested_versions_for`]. ACC drives
    /// any version; this tells a client whether to warn.
    pub fn compat(self, version: &str) -> Compat {
        let Some(v) = parse_version(version) else {
            return Compat::Unknown;
        };
        let (min, max) = self.tested_versions_for(version);
        let (min, max) = (parse_version(min), parse_version(max));
        if min.is_some_and(|min| v < min) {
            Compat::Older
        } else if max.is_some_and(|max| v > max) {
            Compat::Newer
        } else {
            Compat::Tested
        }
    }
}

/// A harness version against the range ACC was tested with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compat {
    /// Within the tested range.
    Tested,
    /// Newer than any tested version: probably fine, new frames are kept as
    /// `Event::Unrecognized`.
    Newer,
    /// Older than the oldest tested version: launching may fail.
    Older,
    /// No version could be read.
    Unknown,
}

/// The first dotted number in a version line: `2.1.296 (Claude Code)`,
/// `codex-cli 0.128.0`, `opencode v2.0.14`, `2026.10.01-e373342`,
/// `grok 2.0.21 (87734434fd21, public 1.0.112) [unified]`.
fn parse_version(line: &str) -> Option<Vec<u64>> {
    line.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|w| w.trim_matches('.'))
        .find(|w| w.contains('.'))
        .and_then(|w| w.split('.').map(|n| n.parse().ok()).collect())
}

/// Whether the version in `line` (read as [`parse_version`] does) is `min`
/// or newer. An unreadable version is not.
#[cfg(feature = "drivers")]
pub(crate) fn version_at_least(line: &str, min: &str) -> bool {
    matches!((parse_version(line), parse_version(min)), (Some(v), Some(min)) if v >= min)
}

/// Root of account profiles, relative to `$HOME`.
pub const PROFILE_ROOT: &str = ".acc/a";

/// Whether `name` can name an account profile: `[A-Za-z0-9._-]+`, no
/// leading dot, at most 64 bytes (one path component, safe unquoted).
pub fn valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// The config directory of `harness`'s account profile `name`, as a
/// `~/`-relative path (`~/.acc/a/claude-code/work`), which the harness is
/// pointed at through [`Harness::config_dir_env`]. `None` when the harness
/// has no such variable or the name isn't valid.
pub fn profile_dir(harness: Harness, name: &str) -> Option<String> {
    harness.config_dir_env()?;
    valid_profile_name(name).then(|| format!("~/{PROFILE_ROOT}/{}/{name}", harness.id()))
}

/// A harness found on a host by [`probe_script`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Availability {
    pub harness: Harness,
    /// Absolute path of the executable.
    pub path: String,
    /// First line of `--version`, when it printed one in time.
    pub version: Option<String>,
    /// That version against the range ACC was tested with.
    pub compat: Compat,
}

/// Script listing which harnesses are installed on the host, using the
/// user's login `PATH`: for each harness, the first of its
/// [`Harness::programs`] found. Parse it with [`parse_probe`].
pub fn probe_script() -> String {
    let programs = Harness::ALL
        .map(|h| format!("'{}'", h.programs().join(" ")))
        .join(" ");
    format!(
        "{prelude}\n\
         if command -v timeout >/dev/null 2>&1; then t='timeout 8'; else t=''; fi\n\
         for ps in {programs}; do\n\
         for p in $ps; do\n\
         path=$(command -v \"$p\" 2>/dev/null) || continue\n\
         case $path in /*) ;; *) continue ;; esac\n\
         v=$($t \"$path\" --version </dev/null 2>/dev/null | head -n 1)\n\
         printf 'H\\t%s\\t%s\\t%s\\n' \"$p\" \"$path\" \"$v\"\n\
         break\n\
         done\n\
         done; true\n",
        prelude = crate::detached::login_path_prelude(),
    )
}

/// Parses the output of [`probe_script`].
pub fn parse_probe(out: &str) -> Vec<Availability> {
    out.lines()
        .filter_map(|line| {
            let mut f = line.strip_prefix("H\t")?.splitn(3, '\t');
            let program = f.next()?;
            let harness = Harness::ALL
                .into_iter()
                .find(|h| h.programs().contains(&program))?;
            let path = f.next()?.to_owned();
            let version = f
                .next()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            let compat = version.as_deref().map_or(Compat::Unknown, |v| harness.compat(v));
            Some(Availability {
                harness,
                path,
                version,
                compat,
            })
        })
        .collect()
}

/// How to start a harness's ACP server (Cursor, Copilot, opencode,
/// Antigravity). Lives
/// here rather than in [`crate::acp`] so launching needs no driver. Cursor takes global flags before
/// the subcommand (`agent --model X [--yolo|--auto-review] acp`). Grok Build 2.x, which replaced
/// the Cursor CLI, takes the same command line (its documented `grok agent stdio` is the same
/// server); [`GROK_NO_AUTO_UPDATE`] keeps it from updating itself under a running session.
pub fn acp_launch_spec(
    harness: Harness,
    model: Option<&str>,
    permission: Option<&str>,
    agent: Option<&str>,
) -> LaunchSpec {
    let mut args: Vec<String> = Vec::new();
    let mut env = Vec::new();
    let model_flag = |args: &mut Vec<String>| {
        if let Some(m) = model {
            args.extend(["--model".to_owned(), m.to_owned()]);
        }
    };
    match harness {
        Harness::Cursor => {
            model_flag(&mut args);
            let perm = cursor_permission_flag(permission);
            if let Some(flag) = perm {
                args.push(flag.into());
            }
            // Cursor Agent 2026.12+ rejects `session/new` in untrusted
            // directories (fresh checkouts, ACC git worktrees under
            // `~/.acc/w/...`) with `-32600 Workspace Trust Required` unless
            // started with `--trust` or `--yolo`. `--trust` trusts the
            // workspace without auto-approving tool calls.
            if perm != Some("--yolo") {
                args.push("--trust".into());
            }
            args.push("acp".into());
            let (k, v) = GROK_NO_AUTO_UPDATE;
            env.push((k.to_owned(), v.to_owned()));
        }
        Harness::Copilot => {
            args.push("--acp".into());
            model_flag(&mut args);
            // Copilot CLI 1.0.107+ applies the agent persona (prompt and
            // tools) at startup in ACP mode.
            if let Some(a) = agent.map(str::trim).filter(|a| !a.is_empty()) {
                args.extend(["--agent".to_owned(), a.to_owned()]);
            }
        }
        // opencode: model is a config option; `opencode acp` does not accept
        // the root TUI's `--auto` flag (rejected as unrecognized in 2.4.5+),
        // so `permission: auto` is answered live by `AcpDriver`.
        Harness::Opencode => {
            args.push("acp".into());
        }
        // agy: `agy acp [--agent A] [--dangerously-skip-permissions]`;
        // model, login and mode are session-level.
        Harness::Antigravity => {
            args.push("acp".into());
            if let Some(a) = agent.map(str::trim).filter(|a| !a.is_empty()) {
                args.extend(["--agent".to_owned(), a.to_owned()]);
            }
            if antigravity_skip_permissions(permission) {
                args.push("--dangerously-skip-permissions".into());
            }
        }
        // vibe: separate `vibe-acp` binary; `vibe-acp` rejects per-session
        // `session/set_config_option` model switches when its active model is
        // fixed by config, so pass a launch model through `VIBE_ACTIVE_MODEL`.
        // Mode/approval policy, thinking level and agent stay session-level.
        Harness::Vibe => {
            if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
                env.push(("VIBE_ACTIVE_MODEL".to_owned(), m.to_owned()));
            }
            return LaunchSpec {
                program: "vibe-acp".to_owned(),
                args,
                env,
                protocol: Protocol::Acp,
                sandbox: None,
            };
        }
        _ => args.push("acp".into()),
    }
    LaunchSpec {
        program: harness.program().to_owned(),
        args,
        env,
        protocol: Protocol::Acp,
        sandbox: None,
    }
}

/// Turns off Grok Build's update checks for the process, like its
/// `--no-auto-update` flag, which the legacy Cursor CLI behind the same
/// `agent` name rejects (`unknown option`); the Cursor CLI ignores the variable.
pub const GROK_NO_AUTO_UPDATE: (&str, &str) = ("GROK_DISABLE_AUTOUPDATER", "1");

/// Cursor CLI flag for a permission / yolo mode, if any. Grok Build 2.x
/// takes the same two (`--yolo` is its `--always-approve`).
pub fn cursor_permission_flag(permission: Option<&str>) -> Option<&'static str> {
    match permission?.trim().to_ascii_lowercase().as_str() {
        "yolo" | "force" | "unrestricted" | "run-everything" | "bypass" => Some("--yolo"),
        "auto-review" | "auto_review" | "auto" => Some("--auto-review"),
        _ => None,
    }
}

/// Whether agy should start with `--dangerously-skip-permissions`: only
/// for yolo / bypass, not for its Auto mode (which still asks for some
/// tools).
pub fn antigravity_skip_permissions(permission: Option<&str>) -> bool {
    matches!(
        permission.map(|p| p.trim().to_ascii_lowercase()).as_deref(),
        Some("yolo" | "force" | "unrestricted" | "run-everything" | "bypass" | "bypasspermissions")
    )
}

/// Whether opencode should start with `--auto`.
pub fn opencode_auto(permission: Option<&str>) -> bool {
    matches!(
        permission.map(|p| p.trim().to_ascii_lowercase()).as_deref(),
        Some("auto" | "yolo" | "allow_all" | "allow-all" | "on" | "true")
    )
}

/// Error returned by [`Harness::from_str`](std::str::FromStr::from_str).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseHarnessError(pub String);

impl std::fmt::Display for ParseHarnessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<_> = Harness::ALL.iter().map(|h| h.slug()).collect();
        write!(
            f,
            "unknown harness {:?} (expected one of: {})",
            self.0,
            names.join(", ")
        )
    }
}

impl std::error::Error for ParseHarnessError {}

impl std::str::FromStr for Harness {
    type Err = ParseHarnessError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Harness::parse(s).ok_or_else(|| ParseHarnessError(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_and_parse_cover_all_harnesses_and_aliases() {
        for h in Harness::ALL {
            assert_eq!(Harness::parse(h.slug()), Some(h));
            assert_eq!(Harness::parse(h.id()), Some(h));
            for p in h.programs() {
                assert_eq!(Harness::parse(p), Some(h));
            }
            assert_eq!(h.slug().parse::<Harness>(), Ok(h));
        }
        assert_eq!(Harness::parse(" CLAUDE-CODE "), Some(Harness::Claude));
        assert_eq!(Harness::parse("agy"), Some(Harness::Antigravity));
        assert_eq!(Harness::parse("grok"), Some(Harness::Cursor));
        assert_eq!(Harness::parse(""), None);
        assert!("not-a-harness".parse::<Harness>().is_err());
    }

    #[test]
    fn ids_are_unique() {
        let mut ids: Vec<_> = Harness::ALL.iter().map(|h| h.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), Harness::ALL.len());
    }

    #[test]
    fn launcher_wraps_program_and_keeps_flags() {
        let spec = LaunchSpec {
            program: "claude".into(),
            args: vec!["-p".into()],
            env: vec![],
            protocol: Protocol::ClaudeStreamJson,
            sandbox: None,
        };
        let l = Launcher {
            prefix: vec![
                "bwrap".into(),
                "--bind".into(),
                "/a".into(),
                "/a".into(),
                "--".into(),
            ],
            program: Some("/usr/bin/claude".into()),
            args: vec!["--dangerously-skip-permissions".into()],
        };
        let w = l.wrap(spec.clone());
        assert_eq!(w.program, "bwrap");
        assert_eq!(
            w.args,
            [
                "--bind",
                "/a",
                "/a",
                "--",
                "/usr/bin/claude",
                "-p",
                "--dangerously-skip-permissions"
            ]
        );
        assert_eq!(l.wrapper(), Some("bwrap"));
        assert_eq!(Launcher::default().wrap(spec.clone()), spec);
    }

    #[test]
    fn claude_resume_appends_flag() {
        let spec = Harness::Claude.launch(Some("abc"));
        assert_eq!(spec.args[spec.args.len() - 2..], ["--resume", "abc"]);
        assert_eq!(spec.protocol, Protocol::ClaudeStreamJson);
    }

    #[test]
    fn claude_resume_never_runs_a_deferred_tool_call() {
        let var = (
            "CLAUDE_CODE_DISABLE_DEFERRED_TOOL_RESUME".to_owned(),
            "1".to_owned(),
        );
        assert!(Harness::Claude.launch(Some("abc")).env.contains(&var));
        assert!(!Harness::Claude.launch(None).env.iter().any(|(k, _)| *k == var.0));
    }

    #[test]
    fn probe_parses_found_harnesses() {
        let out = "H\tclaude\t/u/bin/claude\t2.1.296 (Claude Code)\nH\tagent\t/u/bin/agent\t\nnoise\n";
        let found = parse_probe(out);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].version.as_deref(), Some("2.1.296 (Claude Code)"));
        assert_eq!(found[0].compat, Compat::Tested);
        assert_eq!(found[1].compat, Compat::Unknown);
        assert_eq!(
            (found[1].harness, found[1].version.clone()),
            (Harness::Cursor, None)
        );
        assert!(probe_script().contains("command -v"));
    }

    #[test]
    fn probe_finds_cursor_under_any_of_its_names() {
        let out = "H\tgrok\t/u/bin/grok\tgrok 2.0.21 (87734434fd21, public 1.0.112) [unified]\n";
        let found = parse_probe(out);
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].harness, found[0].path.as_str()),
            (Harness::Cursor, "/u/bin/grok")
        );
        assert_eq!(found[0].compat, Compat::Tested);
        let found = parse_probe("H\tcursor-agent\t/u/bin/cursor-agent\t2026.10.01-e373342\n");
        assert_eq!(found[0].harness, Harness::Cursor);
        assert!(probe_script().contains("'agent cursor-agent grok'"));
        for h in Harness::ALL {
            assert_eq!(h.programs()[0], h.program(), "{h:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn probe_script_runs_under_sh() {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(probe_script())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        // Whatever is installed here, every line must parse.
        assert_eq!(parse_probe(&out).len(), out.lines().count());
    }

    #[test]
    #[cfg(feature = "drivers")]
    fn version_at_least_reads_the_version_line() {
        assert!(version_at_least("1.5.31", "1.5.31"));
        assert!(version_at_least("agy 1.6.0", "1.5.31"));
        assert!(version_at_least("1.10.0", "1.5.31"));
        assert!(!version_at_least("1.5.30", "1.5.31"));
        assert!(!version_at_least("garbage", "1.5.31"));
    }

    #[test]
    fn versions_compare_with_the_tested_range() {
        assert_eq!(Harness::Claude.compat("2.1.296 (Claude Code)"), Compat::Tested);
        assert_eq!(Harness::Claude.compat("2.1.320 (Claude Code)"), Compat::Newer);
        assert_eq!(Harness::Claude.compat("2.1.99 (Claude Code)"), Compat::Older);
        assert_eq!(Harness::Codex.compat("codex-cli 0.128.0"), Compat::Tested);
        assert_eq!(Harness::Cursor.compat("2026.10.01-e373342"), Compat::Tested);
        // Grok Build 2.x, which replaced the Cursor CLI, numbers its versions
        // from 2.0 instead of by date.
        let grok = |v: &str| format!("grok {v} (87734434fd21, public 1.0.112) [unified]");
        assert_eq!(Harness::Cursor.compat(&grok("2.0.5")), Compat::Tested);
        assert_eq!(Harness::Cursor.compat(&grok("2.0.13")), Compat::Tested);
        assert_eq!(Harness::Cursor.compat(&grok("2.0.21")), Compat::Tested);
        assert_eq!(Harness::Cursor.compat(&grok("2.1.0")), Compat::Newer);
        assert_eq!(Harness::Cursor.compat(&grok("2.0.4")), Compat::Older);
        assert_eq!(Harness::Cursor.compat("2026.09.01-abc"), Compat::Older);
        assert_eq!(
            Harness::Cursor.tested_versions_for(&grok("2.0.9")),
            ("2.0.5", "2.0.21")
        );
        assert_eq!(
            Harness::Claude.tested_versions_for("2.1.296"),
            Harness::Claude.tested_versions()
        );
        assert_eq!(Harness::Opencode.compat("opencode v2.0.14"), Compat::Tested);
        assert_eq!(Harness::Opencode.compat("opencode v2.3.0"), Compat::Newer);
        assert_eq!(Harness::Antigravity.compat("agy 1.5.0"), Compat::Tested);
        assert_eq!(Harness::Antigravity.compat("1.5.25"), Compat::Tested);
        assert_eq!(Harness::Antigravity.compat("1.5.31"), Compat::Tested);
        assert_eq!(Harness::Antigravity.compat("1.5.32"), Compat::Newer);
        assert_eq!(Harness::Pi.compat("1.1.0"), Compat::Tested);
        assert_eq!(
            Harness::Copilot.compat("GitHub Copilot CLI 1.0.95."),
            Compat::Tested
        );
        assert_eq!(Harness::Pi.compat("garbage"), Compat::Unknown);
        for h in Harness::ALL {
            let (min, max) = h.tested_versions();
            assert_eq!(
                (h.compat(min), h.compat(max)),
                (Compat::Tested, Compat::Tested),
                "{h:?}"
            );
        }
    }

    #[test]
    fn acp_harnesses_launch_over_acp() {
        for h in Harness::ALL.into_iter().filter(|h| h.native_acp()) {
            let spec = h.launch(None);
            assert_eq!(spec, acp_launch_spec(h, None, None, None));
            assert_eq!(spec.protocol, h.preferred_protocol());
        }
        assert_eq!(Harness::Opencode.launch(None).args, ["acp"]);
        let agy = Harness::Antigravity.launch(None);
        assert_eq!((agy.program.as_str(), agy.args), ("agy", vec!["acp".to_owned()]));
        let vibe = Harness::Vibe.launch(None);
        assert_eq!(
            (vibe.program.as_str(), vibe.args),
            ("vibe-acp", Vec::<String>::new())
        );
        assert!(vibe.env.is_empty());

        let vibe_model = acp_launch_spec(Harness::Vibe, Some("mistral-5-nano"), None, None);
        assert_eq!(vibe_model.program, "vibe-acp");
        assert_eq!(
            vibe_model.env,
            vec![("VIBE_ACTIVE_MODEL".to_owned(), "mistral-5-nano".to_owned())]
        );
    }

    #[test]
    fn cursor_permission_modes_map_to_flags() {
        for p in [
            "yolo",
            " YOLO ",
            "force",
            "unrestricted",
            "run-everything",
            "bypass",
        ] {
            assert_eq!(cursor_permission_flag(Some(p)), Some("--yolo"), "{p:?}");
        }
        for p in ["auto-review", "auto_review", "Auto"] {
            assert_eq!(cursor_permission_flag(Some(p)), Some("--auto-review"), "{p:?}");
        }
        for p in [None, Some(""), Some("default"), Some("nonsense")] {
            assert_eq!(cursor_permission_flag(p), None, "{p:?}");
        }
    }

    #[test]
    fn opencode_auto_accepts_only_approving_modes() {
        for p in ["auto", "yolo", "allow_all", "allow-all", "on", "TRUE", " auto "] {
            assert!(opencode_auto(Some(p)), "{p:?}");
        }
        for p in [None, Some(""), Some("default"), Some("off"), Some("auto-review")] {
            assert!(!opencode_auto(p), "{p:?}");
        }
    }

    #[test]
    fn permission_reaches_the_acp_launch_flags() {
        let cursor = acp_launch_spec(Harness::Cursor, Some("m"), Some("yolo"), None);
        assert_eq!(cursor.args, ["--model", "m", "--yolo", "acp"]);
        let cursor = acp_launch_spec(Harness::Cursor, None, Some("default"), None);
        assert_eq!(cursor.args, ["--trust", "acp"]);
        // Grok Build 2.x behind `agent` must not update itself mid-session;
        // the legacy Cursor CLI rejects `--no-auto-update`, so it is the variable.
        assert_eq!(
            cursor.env,
            [("GROK_DISABLE_AUTOUPDATER".to_owned(), "1".to_owned())]
        );
        assert!(acp_launch_spec(Harness::Copilot, None, None, None).env.is_empty());
        let opencode = acp_launch_spec(Harness::Opencode, None, Some("auto"), None);
        assert_eq!(opencode.args, ["acp"]);
        let opencode = acp_launch_spec(Harness::Opencode, None, Some("default"), None);
        assert_eq!(opencode.args, ["acp"]);
        // Copilot takes no spawn flag for permission.
        let copilot = acp_launch_spec(Harness::Copilot, None, Some("yolo"), None);
        assert_eq!(copilot.args, ["--acp"]);
        let agy = acp_launch_spec(Harness::Antigravity, Some("m"), Some("yolo"), Some(" reviewer "));
        assert_eq!(
            agy.args,
            ["acp", "--agent", "reviewer", "--dangerously-skip-permissions"]
        );
        for p in ["bypass", "bypassPermissions", " YOLO "] {
            assert!(antigravity_skip_permissions(Some(p)), "{p:?}");
        }
        // Auto is a session mode that still asks; it takes no spawn flag.
        for p in [None, Some("auto"), Some("default"), Some("accept-edits")] {
            assert!(!antigravity_skip_permissions(p), "{p:?}");
        }
        let agy = acp_launch_spec(Harness::Antigravity, None, Some("auto"), Some(""));
        assert_eq!(agy.args, ["acp"]);
    }

    #[test]
    fn pi_forces_program_status() {
        let spec = Harness::Pi.launch(None);
        assert!(spec.env.contains(&("PI_PROGRAM_STATUS".into(), "1".into())));
    }

    #[test]
    fn profiles_live_under_acc_a() {
        assert_eq!(
            profile_dir(Harness::Codex, "work").as_deref(),
            Some("~/.acc/a/codex/work")
        );
        assert_eq!(
            profile_dir(Harness::Vibe, "work").as_deref(),
            Some("~/.acc/a/vibe/work")
        );
        assert_eq!(profile_dir(Harness::Codex, "../x"), None);
        assert_eq!(profile_dir(Harness::Codex, ".hidden"), None);
        assert_eq!(profile_dir(Harness::Antigravity, "work"), None);
        assert!(
            Harness::ALL
                .iter()
                .filter(|h| h.config_dir_env().is_some())
                .count()
                == 6
        );
    }
}
