//! Signing a harness in and out on a host.
//!
//! Most harnesses sign in through a browser or a device code, in their own
//! terminal UI: [`terminal_command`] is the script a client runs in a PTY
//! on the host (locally or over SSH) for the user to follow. Where a
//! harness's own CLI stores a key read from stdin, [`api_key_script`] runs
//! it with the key on stdin, never as an argument. [`signout_script`] runs
//! the harness's own logout. Re-run [`crate::status::status_script`]
//! afterwards to confirm.
//!
//! Checked against the CLIs' `--help` (2026-12-16): Claude 2.1.347, Codex
//! 0.177, Cursor Agent 2026.11, Copilot 1.0.126, pi 1.10, opencode 2.5,
//! agy 1.5.30. Only Codex (`login --with-api-key`) and Copilot (`login
//! --with-token`) take a credential on stdin; Claude, Cursor and agy store
//! no API key of their own, opencode only takes one as an argument, and pi
//! signs in only from inside its UI (`/login`).

use acc_core::harness::Harness;
use serde::{Deserialize, Serialize};

use crate::{AccountsError, profile_expr};

/// Exit code when the harness isn't installed on the host.
pub const EXIT_NOT_INSTALLED: u32 = 3;
/// Exit code when the profile's directory doesn't exist (create it first
/// with [`crate::profile::create_script`]).
pub const EXIT_NO_PROFILE: u32 = 4;

/// A way to sign a harness in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignInMethod {
    /// A browser or device-code flow in the harness's terminal UI: run
    /// [`terminal_command`] in a PTY on the host.
    Terminal {
        /// What the user does once it runs, when it isn't obvious (pi).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
    },
    /// A key (or token) on the stdin of [`api_key_script`], stored by the
    /// harness itself.
    ApiKey {
        /// What kind of key, for the prompt ("OpenAI API key").
        label: String,
    },
    /// ACP `authenticate` inside a running session
    /// (`Command::Authenticate`), for the ACP agents.
    Acp,
}

/// The ways `harness` can be signed in, most usual first.
pub fn methods(harness: Harness) -> Vec<SignInMethod> {
    let terminal = SignInMethod::Terminal { hint: None };
    let key = |label: &str| SignInMethod::ApiKey {
        label: label.to_owned(),
    };
    match harness {
        Harness::Claude => vec![terminal],
        Harness::Codex => vec![terminal, key("OpenAI API key")],
        Harness::Cursor | Harness::Antigravity | Harness::Opencode | Harness::Vibe => {
            vec![terminal, SignInMethod::Acp]
        }
        Harness::Copilot => vec![
            terminal,
            key("GitHub token (fine-grained, with Copilot Requests)"),
            SignInMethod::Acp,
        ],
        Harness::Pi => vec![SignInMethod::Terminal {
            hint: Some("type /login and pick a provider".to_owned()),
        }],
    }
}

/// The lines that start a sign-in script: the login `PATH`, the profile's
/// variable when there is one, and `$p` set to the harness program.
fn preamble(harness: Harness, profile: Option<&str>) -> Result<String, AccountsError> {
    let mut s = format!("{}\n", acc_core::detached::login_path_prelude());
    if let Some(name) = profile {
        let dir = profile_expr(harness, name)?;
        let var = harness.config_dir_env().unwrap_or_default();
        s.push_str(&format!(
            "{var}={dir}; export {var}\n\
             [ -d \"${var}\" ] || {{ echo \"no such profile: {name}\" >&2; exit {EXIT_NO_PROFILE}; }}\n"
        ));
    }
    let find = match harness {
        Harness::Cursor => "p=$(command -v agent || command -v cursor-agent)".to_owned(),
        h => format!("p=$(command -v {})", h.program()),
    };
    s.push_str(&format!(
        "{find} || {{ echo \"{} is not installed\" >&2; exit {EXIT_NOT_INSTALLED}; }}\n",
        harness.display_name()
    ));
    Ok(s)
}

/// Script that runs `harness`'s own sign-in, for a PTY on the host. With
/// `profile`, it signs that profile in. `headless` picks the flow that
/// works without a browser on the host (a device code, or a URL to open
/// elsewhere), for SSH hosts.
pub fn terminal_command(
    harness: Harness,
    profile: Option<&str>,
    headless: bool,
) -> Result<String, AccountsError> {
    let args = match harness {
        Harness::Claude => "auth login",
        Harness::Codex if headless => "login --device-auth",
        Harness::Codex => "login",
        Harness::Cursor if headless => {
            return Ok(format!(
                "{}NO_OPEN_BROWSER=1 exec \"$p\" login\n",
                preamble(harness, profile)?
            ));
        }
        Harness::Cursor => "login",
        Harness::Copilot if headless => "login --device-code",
        Harness::Copilot => "login",
        // pi signs in from its own UI (`/login`).
        Harness::Pi => "",
        Harness::Opencode => "auth login",
        Harness::Antigravity if headless => "login --no-browser",
        Harness::Antigravity => "login",
        Harness::Vibe => "--setup",
    };
    Ok(format!("{}exec \"$p\" {args}\n", preamble(harness, profile)?))
}

/// Script that stores the key on its stdin in `harness`'s own store (in
/// `profile` when given). Send the key as the exec's stdin; it never goes
/// on a command line, into launch env or into `spec.json`.
pub fn api_key_script(harness: Harness, profile: Option<&str>) -> Result<String, AccountsError> {
    let args = match harness {
        Harness::Codex => "login --with-api-key",
        Harness::Copilot => "login --with-token",
        h => {
            return Err(AccountsError::Unsupported(format!(
                "{} has no API key store that reads stdin",
                h.display_name()
            )));
        }
    };
    Ok(format!("{}exec \"$p\" {args}\n", preamble(harness, profile)?))
}

/// Script that signs `harness` out (of `profile` when given) with its own
/// logout command.
pub fn signout_script(harness: Harness, profile: Option<&str>) -> Result<String, AccountsError> {
    let args = match harness {
        Harness::Claude => "auth logout",
        Harness::Codex | Harness::Cursor | Harness::Antigravity | Harness::Vibe => "logout",
        Harness::Copilot => {
            return Err(AccountsError::Unsupported(
                "Copilot CLI has no logout command (sign out with ACP `auth/logout`, or remove the token from the keyring)".to_owned(),
            ));
        }
        Harness::Pi => {
            return Err(AccountsError::Unsupported(
                "pi signs out from its own UI (/logout)".to_owned(),
            ));
        }
        Harness::Opencode => {
            return Err(AccountsError::Unsupported(
                "opencode asks which login to remove: run `opencode auth logout` in a terminal".to_owned(),
            ));
        }
    };
    Ok(format!(
        "{}exec \"$p\" {args} </dev/null\n",
        preamble(harness, profile)?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts() {
        let s = terminal_command(Harness::Claude, Some("work"), false).unwrap_or_default();
        assert!(s.contains("CLAUDE_CONFIG_DIR=\"$HOME\"/.acc/a/claude-code/work; export CLAUDE_CONFIG_DIR"));
        assert!(s.ends_with("exec \"$p\" auth login\n"));
        assert!(
            terminal_command(Harness::Codex, None, true)
                .unwrap_or_default()
                .contains("login --device-auth")
        );
        assert!(
            terminal_command(Harness::Cursor, None, true)
                .unwrap_or_default()
                .contains("NO_OPEN_BROWSER=1 exec")
        );
        assert!(matches!(
            terminal_command(Harness::Antigravity, Some("work"), false),
            Err(AccountsError::Unsupported(_))
        ));
        assert!(matches!(
            terminal_command(Harness::Claude, Some("a b"), false),
            Err(AccountsError::InvalidName(_))
        ));
        assert!(
            api_key_script(Harness::Codex, None)
                .unwrap_or_default()
                .ends_with("login --with-api-key\n")
        );
        assert!(api_key_script(Harness::Claude, None).is_err());
        assert!(signout_script(Harness::Copilot, None).is_err());
        assert!(
            signout_script(Harness::Claude, None)
                .unwrap_or_default()
                .contains("auth logout")
        );
        for h in Harness::ALL {
            let m = methods(h);
            assert!(matches!(m[0], SignInMethod::Terminal { .. }));
            // Every advertised key method has a script.
            if m.iter().any(|m| matches!(m, SignInMethod::ApiKey { .. })) {
                assert!(api_key_script(h, None).is_ok());
            }
        }
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod sh_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::{Command, Stdio};

    #[test]
    fn the_key_arrives_on_stdin_only() {
        use std::io::Write as _;
        let home = std::env::temp_dir().join(format!("acc-accounts-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("bin")).unwrap();
        std::fs::create_dir_all(home.join(".acc/a/codex/work")).unwrap();
        // The stub records its arguments, its CODEX_HOME and its stdin.
        let stub = home.join("bin/codex");
        std::fs::write(
            &stub,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >\"$HOME/args\"\nprintf '%s' \"$CODEX_HOME\" >\"$HOME/where\"\ncat >\"$HOME/key\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = api_key_script(Harness::Codex, Some("work")).unwrap();
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .env("HOME", &home)
            .env("PATH", format!("{}:/usr/bin:/bin", home.join("bin").display()))
            .env("SHELL", "/nonexistent")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"sk-secret\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert!(!String::from_utf8_lossy(&out.stdout).contains("sk-secret"));
        let read = |f: &str| std::fs::read_to_string(home.join(f)).unwrap();
        assert_eq!(read("args"), "login --with-api-key\n");
        assert_eq!(read("key"), "sk-secret\n");
        assert_eq!(read("where"), format!("{}/.acc/a/codex/work", home.display()));

        // A profile that doesn't exist yet.
        let script = api_key_script(Harness::Codex, Some("other")).unwrap();
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .env("HOME", &home)
            .env("SHELL", "/nonexistent")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(EXIT_NO_PROFILE as i32));
        let _ = std::fs::remove_dir_all(&home);
    }
}
