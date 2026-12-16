//! Sign-in status, sign-in and account profiles for every harness
//! (`acc_accounts`): scripts to run on the host and pure functions over
//! their output, in acc-accounts' serde shapes. No secret ever comes back
//! from a host; an API key goes out only as the stdin of `accountsApiKeyExec`.

use acc_accounts::{AccountsError, headroom, profile, signin, status};
use wasm_bindgen::prelude::*;

use crate::{AccExec, arg, error, harness, js};

#[wasm_bindgen(typescript_custom_section)]
const TS_ACCOUNTS: &str = r#"
/** One harness's sign-in on a host. */
export interface LoginStatus {
  harness: HarnessId;
  state:
    | { state: "signed_in" }
    | { state: "signed_out" }
    | { state: "unknown"; reason: string }
    | { state: "not_installed" };
  method: "subscription" | "api_key" | "env" | "cloud" | { other: string } | null;
  /** An email address or login name. */
  identity: string | null;
  organization: string | null;
  plan: string | null;
  /** The model provider (pi, opencode; Claude on a cloud). */
  provider: string | null;
  /** Seconds since the Unix epoch. */
  expires_at: number | null;
  /** Credential variables set on the host (names only). */
  env_keys: string[];
  source: "command" | "files";
}

export type SignInMethod =
  | { type: "terminal"; hint?: string }
  | { type: "api_key"; label: string }
  | { type: "acp" };

export interface AccountProfile {
  harness: HarnessId;
  name: string;
}

export interface Headroom {
  /** `null`: the default login. */
  profile: string | null;
  account: string | null;
  quota: Quota | null;
  /** The fullest window's use, 0–100. */
  used_percent: number | null;
}
"#;

fn err(e: AccountsError) -> JsValue {
    let kind = match e {
        AccountsError::Unsupported(_) => "Unsupported",
        _ => "InvalidArgument",
    };
    error(kind, &e.to_string())
}

fn exec(r: Result<String, AccountsError>) -> Result<AccExec, JsValue> {
    r.map(AccExec::script).map_err(err)
}

/// Reports every harness's sign-in on the host (in `profile` when given),
/// for `parseAccountsStatus`. Offline; prints no secrets.
#[wasm_bindgen(js_name = accountsStatusExec)]
pub fn accounts_status_exec(profile: Option<String>) -> AccExec {
    AccExec::script(status::status_script(profile.as_deref()))
}

/// One `LoginStatus` per harness the status script reported on.
#[wasm_bindgen(js_name = parseAccountsStatus, unchecked_return_type = "LoginStatus[]")]
pub fn parse_accounts_status(stdout: &str) -> JsValue {
    js(&status::parse(stdout))
}

/// The ways `harness` can be signed in, most usual first.
#[wasm_bindgen(js_name = accountsSignInMethods, unchecked_return_type = "SignInMethod[]")]
pub fn accounts_sign_in_methods(harness: &str) -> Result<JsValue, JsValue> {
    Ok(js(&signin::methods(self::harness(harness)?)))
}

/// The harness's own sign-in, to run in a PTY on the host. `headless`
/// picks a device-code or paste-the-URL flow for hosts without a browser.
/// Exits 3 when the harness isn't installed, 4 when the profile doesn't
/// exist.
#[wasm_bindgen(js_name = accountsSignInExec)]
pub fn accounts_sign_in_exec(
    harness: &str,
    profile: Option<String>,
    headless: bool,
) -> Result<AccExec, JsValue> {
    exec(signin::terminal_command(
        self::harness(harness)?,
        profile.as_deref(),
        headless,
    ))
}

/// Stores `key` in the harness's own store (Codex API key, Copilot
/// token). The key goes on the script's stdin only.
#[wasm_bindgen(js_name = accountsApiKeyExec)]
pub fn accounts_api_key_exec(harness: &str, profile: Option<String>, key: &str) -> Result<AccExec, JsValue> {
    let script = signin::api_key_script(self::harness(harness)?, profile.as_deref()).map_err(err)?;
    Ok(AccExec {
        script,
        stdin: key.as_bytes().to_vec(),
    })
}

/// Signs the harness out with its own logout command.
#[wasm_bindgen(js_name = accountsSignOutExec)]
pub fn accounts_sign_out_exec(harness: &str, profile: Option<String>) -> Result<AccExec, JsValue> {
    exec(signin::signout_script(
        self::harness(harness)?,
        profile.as_deref(),
    ))
}

/// Lists every account profile on the host, for `parseAccountsProfiles`.
#[wasm_bindgen(js_name = accountsProfilesExec)]
pub fn accounts_profiles_exec() -> AccExec {
    AccExec::script(profile::list_script())
}

#[wasm_bindgen(js_name = parseAccountsProfiles, unchecked_return_type = "AccountProfile[]")]
pub fn parse_accounts_profiles(stdout: &str) -> JsValue {
    js(&profile::parse_list(stdout))
}

/// Makes profile `name`: the harness's default home linked in, without its
/// login. Exits 5 when it exists.
#[wasm_bindgen(js_name = accountsProfileCreateExec)]
pub fn accounts_profile_create_exec(harness: &str, name: &str) -> Result<AccExec, JsValue> {
    exec(profile::create_script(self::harness(harness)?, name))
}

/// Removes profile `name` and its login. Exits 4 when there is none.
#[wasm_bindgen(js_name = accountsProfileRemoveExec)]
pub fn accounts_profile_remove_exec(harness: &str, name: &str) -> Result<AccExec, JsValue> {
    exec(profile::remove_script(self::harness(harness)?, name))
}

/// `harness`'s accounts in `records` (`UsageRecord[]`), the one with the
/// most quota left first, to offer for a `switch_account` command.
#[wasm_bindgen(js_name = accountsHeadroom, unchecked_return_type = "Headroom[]")]
pub fn accounts_headroom(records: JsValue, harness: &str) -> Result<JsValue, JsValue> {
    let records: Vec<acc_core::usage::UsageRecord> = arg(records, "records")?;
    let rollup = acc_core::usage::roll_up(&records, 0);
    Ok(js(&headroom::headroom(&rollup, self::harness(harness)?)))
}
