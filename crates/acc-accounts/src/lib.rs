//! Sign-in status, sign-in and account profiles for every harness, on any
//! host.
//!
//! acc learns about accounts only inside a running session (a quota's
//! `account` and `plan`). This crate answers the questions a client has
//! before launching: is this harness signed in on that host, as whom, on
//! which plan ([`status`]); how to sign it in or out ([`signin`]); and how
//! to keep several accounts per harness side by side ([`profile`]).
//!
//! It keeps to acc's sans-IO rule, like `acc-loadout`: a client runs the
//! POSIX shell scripts it hands out (locally or over SSH) and passes their
//! output back to pure functions. Nothing is installed on the host.
//!
//! **No secrets leave the host.** The scripts pick named, non-secret fields
//! out of the harnesses' files and commands (`sed`/`awk`, no `jq`), never a
//! token or key. For Codex they print the `id_token`'s payload segment only
//! (identity and plan claims, no signature), which [`status::parse`]
//! decodes. An API key reaches a host only on the stdin of
//! [`signin::api_key_script`], which hands it to the harness's own store;
//! acc never keeps it, logs it or puts it in a launch command or
//! `spec.json`.
//!
//! **Profiles.** A profile is a named config directory per harness,
//! `~/.acc/a/<harness>/<name>/` ([`acc_core::harness::profile_dir`]),
//! selected through the harness's own variable
//! ([`acc_core::harness::Harness::config_dir_env`]). A session launched
//! with `LaunchRequest::account` runs under it, and switching accounts is a
//! relaunch the client asks for: acc reports and relaunches, it never
//! switches by itself.

pub mod profile;
pub mod signin;
pub mod status;

#[cfg(feature = "drivers")]
pub mod headroom;

use acc_core::harness::Harness;

/// Why an accounts script couldn't be made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccountsError {
    /// The harness has no such command, store or variable.
    #[error("{0}")]
    Unsupported(String),
    /// The host's answer couldn't be read.
    #[error("can't read the host's answer: {0}")]
    Unreadable(String),
    #[error("invalid profile name: {0}")]
    InvalidName(String),
    #[error("no such profile: {0}")]
    NotFound(String),
}

pub(crate) fn harness_by_id(id: &str) -> Option<Harness> {
    Harness::ALL.into_iter().find(|h| h.id() == id)
}

/// A profile's config directory as a shell expression, or why there is none.
pub(crate) fn profile_expr(harness: Harness, name: &str) -> Result<String, AccountsError> {
    if !acc_core::harness::valid_profile_name(name) {
        return Err(AccountsError::InvalidName(name.to_owned()));
    }
    acc_core::harness::profile_dir(harness, name)
        .map(|dir| acc_core::detached::quote_path(&dir))
        .ok_or_else(|| {
            AccountsError::Unsupported(format!(
                "{} has no config directory variable for profiles",
                harness.display_name()
            ))
        })
}

/// `timeout 8` where the host has it, as [`acc_core::harness::probe_script`]
/// does: a harness that hangs can't stall the whole script.
pub(crate) const TIMEOUT: &str = "if command -v timeout >/dev/null 2>&1; then t='timeout 8'; else t=''; fi\n";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_dirs() {
        assert_eq!(
            profile_expr(Harness::Claude, "work").as_deref(),
            Ok("\"$HOME\"/.acc/a/claude-code/work")
        );
        assert!(matches!(
            profile_expr(Harness::Claude, "../x"),
            Err(AccountsError::InvalidName(_))
        ));
        assert!(matches!(
            profile_expr(Harness::Antigravity, "work"),
            Err(AccountsError::Unsupported(_))
        ));
    }
}
