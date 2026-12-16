//! Sign-in status, sign-in and account profiles for every harness
//! (`acc_accounts`): scripts to run on the host and pure functions over
//! their output. No secret ever comes back from a host; an API key goes
//! out only as the stdin of `accounts_api_key_exec`.

use acc_accounts::{AccountsError, headroom, profile, signin, status};

use crate::AccError;
use crate::acc_types::{AccExec, AccHarness, AccQuota, AccUsageRecord};

fn err(e: AccountsError) -> AccError {
    match e {
        AccountsError::Unsupported(reason) => AccError::Unsupported { reason },
        e => AccError::InvalidArgument {
            reason: e.to_string(),
        },
    }
}

fn exec(r: Result<String, AccountsError>) -> Result<AccExec, AccError> {
    r.map(AccExec::script).map_err(err)
}

/// Whether a harness is signed in.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccLoginState {
    SignedIn,
    SignedOut,
    /// The script couldn't tell (keyring, timeout, unknown answer).
    Unknown {
        reason: String,
    },
    NotInstalled,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccLoginMethod {
    /// An account login (subscription, ChatGPT, GitHub, Google).
    Subscription,
    ApiKey,
    /// A credential from an environment variable.
    Env,
    /// Bedrock, Vertex, Foundry.
    Cloud,
    Other {
        name: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AccLoginSource {
    /// The harness's own status command.
    Command,
    /// Its files (can be stale).
    Files,
}

/// One harness's sign-in on a host.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccLoginStatus {
    pub harness: AccHarness,
    pub state: AccLoginState,
    pub method: Option<AccLoginMethod>,
    /// An email address or login name.
    pub identity: Option<String>,
    pub organization: Option<String>,
    pub plan: Option<String>,
    /// The model provider (pi, opencode; Claude on a cloud).
    pub provider: Option<String>,
    /// Seconds since the Unix epoch.
    pub expires_at: Option<i64>,
    /// Credential variables set on the host (names only).
    pub env_keys: Vec<String>,
    pub source: AccLoginSource,
}

impl From<status::LoginStatus> for AccLoginStatus {
    fn from(s: status::LoginStatus) -> Self {
        Self {
            harness: s.harness.into(),
            state: match s.state {
                status::LoginState::SignedIn => AccLoginState::SignedIn,
                status::LoginState::SignedOut => AccLoginState::SignedOut,
                status::LoginState::Unknown { reason } => AccLoginState::Unknown { reason },
                status::LoginState::NotInstalled => AccLoginState::NotInstalled,
            },
            method: s.method.map(|m| match m {
                status::Method::Subscription => AccLoginMethod::Subscription,
                status::Method::ApiKey => AccLoginMethod::ApiKey,
                status::Method::Env => AccLoginMethod::Env,
                status::Method::Cloud => AccLoginMethod::Cloud,
                status::Method::Other(name) => AccLoginMethod::Other { name },
            }),
            identity: s.identity,
            organization: s.organization,
            plan: s.plan,
            provider: s.provider,
            expires_at: s.expires_at,
            env_keys: s.env_keys,
            source: match s.source {
                status::Source::Command => AccLoginSource::Command,
                status::Source::Files => AccLoginSource::Files,
            },
        }
    }
}

/// A way to sign a harness in.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AccSignInMethod {
    /// Run `accounts_sign_in_exec` in a PTY on the host; `hint` says what
    /// to do once it runs, when that isn't obvious.
    Terminal { hint: Option<String> },
    /// A key on the stdin of `accounts_api_key_exec`.
    ApiKey { label: String },
    /// ACP `authenticate` inside a session (`AccCommand` / auth block).
    Acp,
}

/// An account profile on a host.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccAccountProfile {
    pub harness: AccHarness,
    pub name: String,
}

/// One account of a harness and how much of its quota is used.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccHeadroom {
    /// The profile (`None`: the default login).
    pub profile: Option<String>,
    pub account: Option<String>,
    pub quota: Option<AccQuota>,
    /// The fullest window's use, 0–100.
    pub used_percent: Option<f64>,
}

/// Reports every harness's sign-in on the host (in `profile` when given),
/// for `parse_accounts_status`. Offline; prints no secrets.
#[uniffi::export]
pub fn accounts_status_exec(profile: Option<String>) -> AccExec {
    AccExec::script(status::status_script(profile.as_deref()))
}

/// One entry per harness the status script reported on.
#[uniffi::export]
pub fn parse_accounts_status(stdout: String) -> Vec<AccLoginStatus> {
    status::parse(&stdout).into_iter().map(Into::into).collect()
}

/// The ways `harness` can be signed in, most usual first.
#[uniffi::export]
pub fn accounts_sign_in_methods(harness: AccHarness) -> Vec<AccSignInMethod> {
    signin::methods(harness.into())
        .into_iter()
        .map(|m| match m {
            signin::SignInMethod::Terminal { hint } => AccSignInMethod::Terminal { hint },
            signin::SignInMethod::ApiKey { label } => AccSignInMethod::ApiKey { label },
            signin::SignInMethod::Acp => AccSignInMethod::Acp,
        })
        .collect()
}

/// The harness's own sign-in, to run in a PTY on the host. `headless`
/// picks a device-code or paste-the-URL flow for hosts without a browser.
/// Exits 3 when the harness isn't installed, 4 when the profile doesn't
/// exist.
#[uniffi::export]
pub fn accounts_sign_in_exec(
    harness: AccHarness,
    profile: Option<String>,
    headless: bool,
) -> Result<AccExec, AccError> {
    exec(signin::terminal_command(
        harness.into(),
        profile.as_deref(),
        headless,
    ))
}

/// Stores `key` in the harness's own store (Codex API key, Copilot
/// token). The key goes on the script's stdin only.
#[uniffi::export]
pub fn accounts_api_key_exec(
    harness: AccHarness,
    profile: Option<String>,
    key: String,
) -> Result<AccExec, AccError> {
    let script = signin::api_key_script(harness.into(), profile.as_deref()).map_err(err)?;
    Ok(AccExec {
        script,
        stdin: key.into_bytes(),
    })
}

/// Signs the harness out with its own logout command.
#[uniffi::export]
pub fn accounts_sign_out_exec(harness: AccHarness, profile: Option<String>) -> Result<AccExec, AccError> {
    exec(signin::signout_script(harness.into(), profile.as_deref()))
}

/// Lists every account profile on the host, for `parse_accounts_profiles`.
#[uniffi::export]
pub fn accounts_profiles_exec() -> AccExec {
    AccExec::script(profile::list_script())
}

#[uniffi::export]
pub fn parse_accounts_profiles(stdout: String) -> Vec<AccAccountProfile> {
    profile::parse_list(&stdout)
        .into_iter()
        .map(|p| AccAccountProfile {
            harness: p.harness.into(),
            name: p.name,
        })
        .collect()
}

/// Makes profile `name`: the harness's default home linked in, without its
/// login. Exits 5 when it exists.
#[uniffi::export]
pub fn accounts_profile_create_exec(harness: AccHarness, name: String) -> Result<AccExec, AccError> {
    exec(profile::create_script(harness.into(), &name))
}

/// Removes profile `name` and its login. Exits 4 when there is none.
#[uniffi::export]
pub fn accounts_profile_remove_exec(harness: AccHarness, name: String) -> Result<AccExec, AccError> {
    exec(profile::remove_script(harness.into(), &name))
}

/// `harness`'s accounts in `records`, the one with the most quota left
/// first, to offer for `AccCommand::SwitchAccount`.
#[uniffi::export]
pub fn accounts_headroom(records: Vec<AccUsageRecord>, harness: AccHarness) -> Vec<AccHeadroom> {
    let records: Vec<_> = records.into_iter().map(Into::into).collect();
    let rollup = acc_core::usage::roll_up(&records, 0);
    headroom::headroom(&rollup, harness.into())
        .into_iter()
        .map(|h| AccHeadroom {
            profile: h.profile,
            account: h.account,
            quota: h.quota.map(Into::into),
            used_percent: h.used_percent,
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn accounts_through_ffi() {
        assert!(
            accounts_status_exec(Some("work".into()))
                .script
                .contains(".acc/a/")
        );
        let all = parse_accounts_status("X\tcodex\t0\nK\tcodex\tmethod\tapi_key\nN\tpi\n".into());
        assert_eq!(all[0].method, Some(AccLoginMethod::ApiKey));
        assert_eq!(all[1].state, AccLoginState::NotInstalled);
        let key = accounts_api_key_exec(AccHarness::Codex, None, "sk-x".into()).unwrap();
        assert!(!key.script.contains("sk-x") && key.stdin == b"sk-x");
        assert!(matches!(
            accounts_api_key_exec(AccHarness::Claude, None, "k".into()),
            Err(AccError::Unsupported { .. })
        ));
        assert!(matches!(
            accounts_profile_create_exec(AccHarness::Claude, "a/b".into()),
            Err(AccError::InvalidArgument { .. })
        ));
        assert_eq!(
            parse_accounts_profiles("profile\tcodex\tme\n".into())[0].harness,
            AccHarness::Codex
        );
        assert!(accounts_headroom(vec![], AccHarness::Claude).is_empty());
    }
}
