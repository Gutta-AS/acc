//! Several accounts per harness: named config directories.
//!
//! A profile is `~/.acc/a/<harness>/<name>/`, which a session uses through
//! the harness's own variable (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, ...; see
//! [`acc_core::harness::Harness::config_dir_env`]) when launched with
//! `LaunchRequest::account`. [`create_script`] makes one that shares
//! everything with the harness's default home except the login: each entry
//! of the default home is symlinked in, the credential files are not. The
//! profile's own sessions, instructions, skills and settings are therefore
//! the default ones, so a session can move between accounts and resume
//! (Claude 2.1.347 stops reading `~/.claude` instructions when
//! `CLAUDE_CONFIG_DIR` is set; the links keep them).
//!
//! Sign a new profile in with [`crate::signin::terminal_command`] and check
//! it with [`crate::status::status_script`].
//!
//! Not yet verified on macOS, where Claude, Copilot and Cursor keep tokens
//! in the Keychain: whether each profile gets its own entry there.

use acc_core::harness::{Harness, PROFILE_ROOT};
use serde::{Deserialize, Serialize};

use crate::{AccountsError, harness_by_id, profile_expr};

/// Exit code of [`create_script`] when the profile already exists.
pub const EXIT_CONFLICT: u32 = 5;
/// Exit code of [`remove_script`] when there is no such profile.
pub const EXIT_NO_PROFILE: u32 = crate::signin::EXIT_NO_PROFILE;

/// One profile on a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub harness: Harness,
    pub name: String,
}

/// The harness's default home, as a shell expression, and the entries in
/// it that hold the login and so stay per profile (`case` patterns).
fn home_and_secrets(harness: Harness) -> Option<(&'static str, &'static str)> {
    Some(match harness {
        Harness::Claude => (
            "\"$HOME\"/.claude",
            ".credentials.json|.claude.json|.claude.json.*",
        ),
        Harness::Codex => ("\"$HOME\"/.codex", "auth.json|auth.json.*"),
        // `cli-config.json` keeps the signed-in user (`authInfo`).
        Harness::Cursor => ("\"$HOME\"/.cursor", "auth.json|cli-config.json"),
        // `config.json` names the signed-in users and can hold a
        // plain-text token.
        Harness::Copilot => ("\"$HOME\"/.copilot", "config.json"),
        Harness::Pi => ("\"$HOME\"/.pi/agent", "auth.json|auth.json.*"),
        Harness::Vibe => (
            "\"$HOME\"/.vibe",
            ".env|auth_mechanism.json|oidc_tokens.json|oidc_tokens.sealed.json|whoami_cache.json|api_key_scope.json",
        ),
        Harness::Opencode | Harness::Antigravity => return None,
    })
}

/// Script that creates profile `name` for `harness` (see the module doc).
/// Exits [`EXIT_CONFLICT`] if it exists. Prints the directory it made.
pub fn create_script(harness: Harness, name: &str) -> Result<String, AccountsError> {
    let dst = profile_expr(harness, name)?;
    let (src, secrets) = home_and_secrets(harness)
        .ok_or_else(|| AccountsError::Unsupported(format!("{} has no profiles", harness.display_name())))?;
    Ok(format!(
        "src={src}\n\
         dst={dst}\n\
         if [ -e \"$dst\" ] || [ -L \"$dst\" ]; then echo \"profile exists: $dst\" >&2; exit {EXIT_CONFLICT}; fi\n\
         mkdir -p \"$dst\" && chmod 700 \"$dst\" || exit 1\n\
         if [ -d \"$src\" ]; then for e in \"$src\"/* \"$src\"/.[!.]* \"$src\"/..?*; do\n\
         \x20 [ -e \"$e\" ] || [ -L \"$e\" ] || continue\n\
         \x20 n=${{e##*/}}\n\
         \x20 case $n in {secrets}) continue ;; esac\n\
         \x20 ln -s \"$e\" \"$dst/$n\" || exit 1\n\
         done; fi\n\
         printf '%s\\n' \"$(cd \"$dst\" && pwd -P)\"\n"
    ))
}

/// Script listing every profile on the host, for [`parse_list`].
pub fn list_script() -> String {
    format!(
        "for d in \"$HOME\"/{PROFILE_ROOT}/*/*/; do\n\
         \x20 [ -d \"$d\" ] || continue\n\
         \x20 d=${{d%/}}; n=${{d##*/}}; h=${{d%/*}}; h=${{h##*/}}\n\
         \x20 printf 'profile\\t%s\\t%s\\n' \"$h\" \"$n\"\n\
         done; true\n"
    )
}

/// Reads [`list_script`]'s output.
pub fn parse_list(stdout: &str) -> Vec<Profile> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut f = line.strip_prefix("profile\t")?.splitn(2, '\t');
            let harness = harness_by_id(f.next()?)?;
            let name = f.next()?;
            acc_core::harness::valid_profile_name(name).then(|| Profile {
                harness,
                name: name.to_owned(),
            })
        })
        .collect()
}

/// Script that removes profile `name` (its login with it; the shared
/// entries are links and stay in the default home). Exits
/// [`EXIT_NO_PROFILE`] if it doesn't exist.
pub fn remove_script(harness: Harness, name: &str) -> Result<String, AccountsError> {
    let dir = profile_expr(harness, name)?;
    Ok(format!(
        "d={dir}\n\
         [ -d \"$d\" ] || {{ echo \"no such profile: {name}\" >&2; exit {EXIT_NO_PROFILE}; }}\n\
         rm -rf \"$d\"\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing() {
        let out =
            "profile\tclaude-code\twork\nprofile\tcodex\tme\nprofile\tnope\tx\nprofile\tcodex\t.hidden\n";
        assert_eq!(
            parse_list(out),
            [
                Profile {
                    harness: Harness::Claude,
                    name: "work".into()
                },
                Profile {
                    harness: Harness::Codex,
                    name: "me".into()
                }
            ]
        );
        assert!(create_script(Harness::Opencode, "x").is_err());
        assert!(create_script(Harness::Claude, "../x").is_err());
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod sh_tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    fn sh(home: &Path, script: &str) -> (String, Option<i32>) {
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .env("HOME", home)
            .output()
            .unwrap();
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            out.status.code(),
        )
    }

    #[test]
    fn a_profile_shares_all_but_the_login() {
        let home = std::env::temp_dir().join(format!("acc-accounts-profile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let claude = home.join(".claude");
        std::fs::create_dir_all(claude.join("projects/p")).unwrap();
        std::fs::write(claude.join(".credentials.json"), "{}").unwrap();
        std::fs::write(claude.join("CLAUDE.md"), "be brief").unwrap();
        std::fs::write(claude.join("settings.json"), "{}").unwrap();

        let (out, code) = sh(&home, &create_script(Harness::Claude, "work").unwrap());
        assert_eq!(code, Some(0));
        let dir = home.join(".acc/a/claude-code/work");
        assert_eq!(out.trim(), dir.canonicalize().unwrap().to_string_lossy());
        assert_eq!(
            std::fs::read_link(dir.join("CLAUDE.md")).unwrap(),
            claude.join("CLAUDE.md")
        );
        assert!(dir.join("projects/p").is_dir());
        assert!(dir.join("settings.json").exists());
        assert!(!dir.join(".credentials.json").exists());
        assert_eq!(
            sh(&home, &create_script(Harness::Claude, "work").unwrap()).1,
            Some(EXIT_CONFLICT as i32)
        );

        // A harness never used here gets an empty profile.
        assert_eq!(
            sh(&home, &create_script(Harness::Codex, "work").unwrap()).1,
            Some(0)
        );

        let (out, _) = sh(&home, &list_script());
        let mut list = parse_list(&out);
        list.sort_by_key(|p| p.harness.id());
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].harness, Harness::Claude);

        assert_eq!(
            sh(&home, &remove_script(Harness::Claude, "work").unwrap()).1,
            Some(0)
        );
        assert!(!dir.exists());
        assert!(claude.join("CLAUDE.md").exists(), "the shared files stay");
        assert_eq!(
            sh(&home, &remove_script(Harness::Claude, "work").unwrap()).1,
            Some(EXIT_NO_PROFILE as i32)
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
