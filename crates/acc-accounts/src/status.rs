//! Whether each harness on a host is signed in, as whom and on which plan.
//!
//! [`status_script`] covers every harness in one run, offline: it asks the
//! harness's own status command where there is one that answers without
//! the network, and reads named fields from its files otherwise. Each
//! harness block is guarded by `command -v` and `timeout`. [`parse`] turns
//! the output into one [`LoginStatus`] per harness.
//!
//! The script prints tab-separated tagged lines, `<tag>\t<harness id>\t…`:
//!
//! | Tag | Fields | Meaning |
//! |---|---|---|
//! | `N` | | the harness isn't installed |
//! | `X` | exit code | exit code of its status command |
//! | `K` | key, value | a named, non-secret field |
//! | `E` | variable | a credential variable is set (name only) |
//! | `F` | what | a credential file exists (never its contents) |
//! | `P` | provider, method, active | a stored provider login (pi, opencode) |
//! | `T` | payload | Codex's `id_token` payload segment (claims only) |
//!
//! and one `O\t<uname -s>` line first.

use std::collections::BTreeMap;

use acc_core::harness::Harness;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{TIMEOUT, harness_by_id, profile_expr};

/// One harness's sign-in on a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginStatus {
    pub harness: Harness,
    pub state: LoginState,
    /// How it is signed in, when it is.
    pub method: Option<Method>,
    /// Who: an email address or login name, when the harness keeps one.
    pub identity: Option<String>,
    pub organization: Option<String>,
    /// The harness's own plan name (`max`, `plus`, `individual`, ...).
    pub plan: Option<String>,
    /// The model provider the login is for (pi, opencode: several
    /// providers comma-separated; Claude: `bedrock`, `vertex`, ...).
    pub provider: Option<String>,
    /// When the login runs out, seconds since the Unix epoch.
    pub expires_at: Option<i64>,
    /// Credential environment variables set on the host (names only).
    /// The harness may use them instead of, or before, its stored login.
    pub env_keys: Vec<String>,
    /// Where the answer came from, so a client can show how sure it is.
    pub source: Source,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LoginState {
    SignedIn,
    SignedOut,
    /// The script couldn't tell (credentials in the system keyring, a
    /// timeout, an unknown answer).
    Unknown {
        reason: String,
    },
    NotInstalled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// An account login through the browser or a device code (a
    /// subscription, ChatGPT, GitHub, Google).
    Subscription,
    /// An API key in the harness's own store.
    ApiKey,
    /// A credential from an environment variable.
    Env,
    /// A cloud provider's credentials (Bedrock, Vertex, Foundry).
    Cloud,
    Other(String),
}

/// What the answer rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The harness's own status command.
    Command,
    /// Reading its files (a credential file can be stale or revoked).
    Files,
}

/// Credential variables each harness reads, reported by name when set.
fn env_vars(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Claude => &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
        ],
        Harness::Codex => &["OPENAI_API_KEY", "CODEX_API_KEY"],
        Harness::Cursor => &["CURSOR_API_KEY"],
        Harness::Copilot => &["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"],
        Harness::Antigravity => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        Harness::Vibe => &["MISTRAL_API_KEY"],
        // Multi-provider: the provider decides, and `pi auth check` /
        // opencode's store already say.
        Harness::Pi | Harness::Opencode => &[],
    }
}

/// Shell helpers. `acc_kv H KEYS [FILE]` prints `K\tH\tkey\tvalue` for each
/// scalar JSON field whose key matches the extended regex `KEYS`, in
/// pretty-printed or compact JSON (one level of splitting is enough for the
/// files read here). Only keys named by this crate are ever printed.
/// `acc_env H VAR...` prints `E\tH\tVAR` for each variable set.
/// `acc_prov H FILE` prints `P\tH\tprovider\ttype\t` for each provider of a
/// pretty-printed `{ "provider": { "type": ... } }` file.
const HELPERS: &str = r#"acc_tab=$(printf '\t')
acc_kv() { acc_h=$1 acc_k=$2; shift 2; awk '{gsub(/,[ \t]*"/, ",\n\""); gsub(/\{[ \t]*"/, "{\n\"")} 1' "$@" 2>/dev/null | sed -n -E "s/^[[:space:]]*\"($acc_k)\"[[:space:]]*:[[:space:]]*(\"([^\"]*)\"|(true|false|-?[0-9][0-9.eE+-]*)).*/K$acc_tab$acc_h$acc_tab\\1$acc_tab\\3\\4/p"; }
acc_env() { acc_h=$1; shift; for acc_v in "$@"; do eval "[ -n \"\${$acc_v:-}\" ]" && printf 'E\t%s\t%s\n' "$acc_h" "$acc_v"; done; true; }
acc_prov() { awk -F'"' -v h="$1" '/^  "[^"]+"[ \t]*:[ \t]*\{/ {p=$2; print "P\t" h "\t" p "\t\t"; next} p!="" && /^    "type"[ \t]*:/ {print "P\t" h "\t" p "\t" $4 "\t"; p=""}' "$2" 2>/dev/null; }
"#;

/// Script reporting every harness's sign-in on the host, for [`parse`].
/// With `profile`, each harness that supports profiles is probed inside
/// that profile's directory ([`crate::profile`]) and the rest are left
/// out, as are harnesses without that profile.
pub fn status_script(profile: Option<&str>) -> String {
    let mut s = format!(
        "{prelude}\n{TIMEOUT}{HELPERS}printf 'O\\t%s\\n' \"$(uname -s 2>/dev/null)\"\n",
        prelude = acc_core::detached::login_path_prelude(),
    );
    for h in Harness::ALL {
        let setup = match profile {
            None => String::new(),
            Some(name) => {
                let (Ok(dir), Some(var)) = (profile_expr(h, name), h.config_dir_env()) else {
                    continue;
                };
                format!("{var}={dir}; export {var}\n[ -d \"${var}\" ] || exit 0\n")
            }
        };
        let env = env_vars(h).join(" ");
        let program = match h {
            // Cursor's CLI is `agent`, also installed as `cursor-agent`.
            Harness::Cursor => "p=$(command -v agent || command -v cursor-agent)".to_owned(),
            _ => format!("p=$(command -v {})", h.program()),
        };
        s.push_str(&format!(
            "(\nh={id}\n{setup}{program} || {{ printf 'N\\t%s\\n' \"$h\"; exit 0; }}\n\
             acc_env \"$h\" {env}\n{body})\n",
            id = h.id(),
            body = block(h, profile.is_some()),
        ));
    }
    s.push_str("true\n");
    s
}

/// The harness-specific part of [`status_script`]; `$h`, `$p` (the
/// program) and `$t` (the timeout) are set.
fn block(harness: Harness, in_profile: bool) -> String {
    match harness {
        // `claude auth status --json` answers offline (exit 0 signed in, 1
        // not); older versions lack it, so the files are read as well.
        Harness::Claude => "o=$($t \"$p\" auth status --json </dev/null 2>/dev/null); x=$?\n\
             printf 'X\\t%s\\t%s\\n' \"$h\" \"$x\"\n\
             printf '%s\\n' \"$o\" | acc_kv \"$h\" 'loggedIn|authMethod|apiProvider|email|orgName|subscriptionType|loginExpiresAt'\n\
             [ -f \"${CLAUDE_CONFIG_DIR:-$HOME/.claude}/.credentials.json\" ] && printf 'F\\t%s\\tcredentials\\n' \"$h\"\n\
             acc_kv \"$h\" 'emailAddress|organizationName|billingType' \"${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json\"\n"
            .to_owned(),
        // `codex login status` names the method; the text is matched here
        // so an API key's redacted prefix never leaves the host.
        Harness::Codex => "o=$($t \"$p\" login status </dev/null 2>&1); x=$?\n\
             printf 'X\\t%s\\t%s\\n' \"$h\" \"$x\"\n\
             case $o in *ChatGPT*) m=chatgpt ;; *[Aa][Pp][Ii]\\ [Kk]ey*) m=api_key ;; *[Aa]ccess\\ token*) m=access_token ;; *) m= ;; esac\n\
             [ -n \"$m\" ] && printf 'K\\t%s\\tmethod\\t%s\\n' \"$h\" \"$m\"\n\
             f=${CODEX_HOME:-$HOME/.codex}/auth.json\n\
             if [ -f \"$f\" ]; then\n\
             \x20 acc_kv \"$h\" 'auth_mode' \"$f\"\n\
             \x20 tok=$(sed -n 's/.*\"id_token\"[[:space:]]*:[[:space:]]*\"[^\".]*\\.\\([^\".]*\\)\\..*/\\1/p' \"$f\" | head -n 1)\n\
             \x20 [ -n \"$tok\" ] && printf 'T\\t%s\\t%s\\n' \"$h\" \"$tok\"\n\
             fi\n"
            .to_owned(),
        // `agent status` asks the network and always exits 0, so the files
        // are read instead: tokens in `auth.json`, the email in
        // `cli-config.json`.
        Harness::Cursor => {
            let dirs = if in_profile {
                "\"$CURSOR_CONFIG_DIR\""
            } else {
                "${CURSOR_CONFIG_DIR:+\"$CURSOR_CONFIG_DIR\"} \"${XDG_CONFIG_HOME:-$HOME/.config}/cursor\" \"$HOME/.cursor\""
            };
            format!(
                "for d in {dirs}; do\n\
                 \x20 [ -f \"$d/auth.json\" ] && grep -q '\"accessToken\"' \"$d/auth.json\" && {{ printf 'F\\t%s\\tcredentials\\n' \"$h\"; break; }}\n\
                 done\n\
                 for d in {dirs}; do\n\
                 \x20 if [ -f \"$d/cli-config.json\" ]; then acc_kv \"$h\" 'email' \"$d/cli-config.json\" | head -n 1; break; fi\n\
                 done\n"
            )
        }
        // No status command: `config.json` names the logged-in users (it
        // allows `//` comments); the token itself sits in the keyring.
        Harness::Copilot => {
            let cache = if in_profile {
                ""
            } else {
                "for c in \"${XDG_CACHE_HOME:-$HOME/.cache}/copilot/copilot-user-cache.json\" \"$HOME/Library/Caches/copilot/copilot-user-cache.json\"; do\n\
                 \x20 [ -f \"$c\" ] && { acc_kv \"$h\" 'copilot_plan' \"$c\" | head -n 1; break; }\n\
                 done\n"
            };
            format!(
                "f=${{COPILOT_HOME:-$HOME/.copilot}}/config.json\n\
                 if [ -f \"$f\" ]; then\n\
                 \x20 grep -v '^[[:space:]]*//' \"$f\" | acc_kv \"$h\" 'login' | head -n 1\n\
                 \x20 grep -q 'lastLoggedInUser\\|last_logged_in_user\\|loggedInUsers\\|logged_in_users' \"$f\" && printf 'K\\t%s\\tusers\\ttrue\\n' \"$h\"\n\
                 fi\n{cache}"
            )
        }
        // `pi auth check` for the default provider (else the first one
        // stored), offline and without refreshing. Never `--credentials`.
        Harness::Pi => "d=${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}\n\
             acc_prov \"$h\" \"$d/auth.json\"\n\
             prov=$(acc_kv \"$h\" 'defaultProvider' \"$d/settings.json\" | head -n 1 | cut -f 4)\n\
             [ -n \"$prov\" ] || prov=$(acc_prov \"$h\" \"$d/auth.json\" | head -n 1 | cut -f 3)\n\
             if [ -n \"$prov\" ]; then\n\
             \x20 printf 'K\\t%s\\tprovider\\t%s\\n' \"$h\" \"$prov\"\n\
             \x20 o=$($t \"$p\" auth check --provider \"$prov\" --json --no-refresh --offline </dev/null 2>/dev/null); x=$?\n\
             \x20 printf 'X\\t%s\\t%s\\n' \"$h\" \"$x\"\n\
             \x20 printf '%s\\n' \"$o\" | acc_kv \"$h\" 'status|authType|reason'\n\
             fi\n"
            .to_owned(),
        // `opencode auth list` can hang, so its store is read directly:
        // the `credential` and `account` tables (never their token
        // columns), else the legacy `auth.json`.
        Harness::Opencode => "d=${XDG_DATA_HOME:-$HOME/.local/share}/opencode\n\
             if command -v sqlite3 >/dev/null 2>&1 && [ -f \"$d/opencode.db\" ]; then\n\
             \x20 printf 'K\\t%s\\tstore\\tdb\\n' \"$h\"\n\
             \x20 $t sqlite3 -readonly -separator \"$acc_tab\" \"$d/opencode.db\" 'select integration_id, label, active from credential' 2>/dev/null | awk -v h=\"$h\" '{print \"P\\t\" h \"\\t\" $0}'\n\
             \x20 $t sqlite3 -readonly \"$d/opencode.db\" 'select email from account' 2>/dev/null | head -n 1 | awk -v h=\"$h\" '{print \"K\\t\" h \"\\temail\\t\" $0}'\n\
             elif [ -f \"$d/auth.json\" ]; then\n\
             \x20 printf 'K\\t%s\\tstore\\tfile\\n' \"$h\"\n\
             \x20 acc_prov \"$h\" \"$d/auth.json\"\n\
             fi\n"
            .to_owned(),
        // `agy login --status`: exit 0 and "Signed in as X (Method)." or 1.
        Harness::Antigravity => "o=$($t \"$p\" login --status </dev/null 2>&1); x=$?\n\
             printf 'X\\t%s\\t%s\\n' \"$h\" \"$x\"\n\
             printf '%s\\n' \"$o\" | sed -n \"s/^.*Signed in as /K${acc_tab}$h${acc_tab}signed_in_as${acc_tab}/p\" | head -n 1\n"
            .to_owned(),
        // Vibe keeps its auth mode in `auth_mechanism.json`, cached account
        // metadata in `whoami_cache.json`, and tokens/keys in the OS keyring
        // or `$VIBE_HOME/{oidc_tokens*.json,.env}` (never printed).
        Harness::Vibe => "d=${VIBE_HOME:-$HOME/.vibe}\n\
             [ -f \"$d/auth_mechanism.json\" ] && acc_kv \"$h\" 'mechanism' \"$d/auth_mechanism.json\"\n\
             [ -f \"$d/whoami_cache.json\" ] && acc_kv \"$h\" 'plan_name|organization_name|workspace_name' \"$d/whoami_cache.json\"\n\
             if [ -f \"$d/oidc_tokens.json\" ] || [ -f \"$d/oidc_tokens.sealed.json\" ]; then printf 'F\\t%s\\toidc\\n' \"$h\"; fi\n\
             if [ -f \"$d/.env\" ] && grep -q '^[[:space:]]*MISTRAL_API_KEY=[^[:space:]]' \"$d/.env\" 2>/dev/null; then printf 'F\\t%s\\tapi_key\\n' \"$h\"; fi\n"
            .to_owned(),
    }
}

/// What the script said about one harness.
#[derive(Default)]
struct Raw {
    seen: bool,
    missing: bool,
    exit: Option<i32>,
    keys: BTreeMap<String, String>,
    env: Vec<String>,
    files: Vec<String>,
    /// (provider, method, active)
    providers: Vec<(String, String, bool)>,
    token: Option<String>,
}

impl Raw {
    fn key(&self, k: &str) -> Option<String> {
        self.keys
            .get(k)
            .filter(|v| !v.is_empty() && *v != "null")
            .cloned()
    }
}

/// Reads [`status_script`]'s output: one entry per harness it reported on,
/// in [`Harness::ALL`] order.
pub fn parse(stdout: &str) -> Vec<LoginStatus> {
    let mut raw: BTreeMap<usize, Raw> = BTreeMap::new();
    let mut os = String::new();
    for line in stdout.lines() {
        let mut f = line.splitn(5, '\t');
        let tag = f.next().unwrap_or("");
        let id = f.next().unwrap_or("");
        if tag == "O" {
            id.clone_into(&mut os);
            continue;
        }
        let Some(h) = harness_by_id(id) else { continue };
        let index = Harness::ALL.iter().position(|x| *x == h).unwrap_or(0);
        let r = raw.entry(index).or_default();
        r.seen = true;
        let a = f.next().unwrap_or("");
        let b = f.next().unwrap_or("");
        let c = f.next().unwrap_or("");
        match tag {
            "N" => r.missing = true,
            "X" => r.exit = a.trim().parse().ok(),
            // The first value for a key wins (command before files).
            "K" => {
                r.keys.entry(a.to_owned()).or_insert_with(|| b.to_owned());
            }
            "E" => r.env.push(a.to_owned()),
            "F" => r.files.push(a.to_owned()),
            "P" if !a.is_empty() => {
                let active = c.trim() != "0";
                match r.providers.iter_mut().find(|p| p.0 == a) {
                    Some(p) if p.1.is_empty() => p.1 = b.to_owned(),
                    Some(_) => {}
                    None => r.providers.push((a.to_owned(), b.to_owned(), active)),
                }
            }
            "T" => r.token = Some(a.to_owned()),
            _ => {}
        }
    }
    let darwin = os == "Darwin";
    raw.into_iter()
        .filter(|(_, r)| r.seen)
        .map(|(i, r)| {
            let harness = Harness::ALL[i];
            if r.missing {
                return LoginStatus::new(harness, LoginState::NotInstalled, Source::Files, r.env);
            }
            match harness {
                Harness::Claude => claude(r),
                Harness::Codex => codex(r),
                Harness::Cursor => cursor(r, darwin),
                Harness::Copilot => copilot(r),
                Harness::Pi => pi(r),
                Harness::Opencode => opencode(r),
                Harness::Antigravity => antigravity(r),
                Harness::Vibe => vibe(r, darwin),
            }
        })
        .collect()
}

impl LoginStatus {
    fn new(harness: Harness, state: LoginState, source: Source, env_keys: Vec<String>) -> Self {
        Self {
            harness,
            state,
            method: None,
            identity: None,
            organization: None,
            plan: None,
            provider: None,
            expires_at: None,
            env_keys,
            source,
        }
    }

    /// Signed in through an environment variable when nothing else says so.
    fn env_fallback(mut self) -> Self {
        if self.state != LoginState::SignedIn && !self.env_keys.is_empty() {
            self.state = LoginState::SignedIn;
            self.method = Some(Method::Env);
        }
        self
    }
}

fn unknown(reason: &str) -> LoginState {
    LoginState::Unknown {
        reason: reason.to_owned(),
    }
}

/// The state a status command's exit code gives (0 in, 1 out).
fn by_exit(exit: Option<i32>) -> LoginState {
    match exit {
        Some(0) => LoginState::SignedIn,
        Some(1) => LoginState::SignedOut,
        Some(124) => unknown("the status command timed out"),
        Some(code) => unknown(&format!("the status command exited with {code}")),
        None => unknown("no status command ran"),
    }
}

fn claude(r: Raw) -> LoginStatus {
    let mut s = LoginStatus::new(Harness::Claude, unknown(""), Source::Command, r.env.clone());
    if let Some(logged_in) = r.key("loggedIn") {
        s.state = if logged_in == "true" {
            LoginState::SignedIn
        } else {
            LoginState::SignedOut
        };
        s.method = r
            .key("authMethod")
            .filter(|m| m != "none")
            .map(|m| match m.as_str() {
                "claude.ai" | "oauth" | "oauth_token" => Method::Subscription,
                "console" | "api_key" | "apiKey" | "console_key" => Method::ApiKey,
                "third_party" | "bedrock" | "vertex" | "foundry" => Method::Cloud,
                _ => Method::Other(m),
            });
        if let Some(p) = r.key("apiProvider").filter(|p| p != "firstParty") {
            s.method = Some(Method::Cloud);
            s.provider = Some(p);
        }
        s.identity = r.key("email");
        s.organization = r.key("orgName");
        s.plan = r.key("subscriptionType");
        s.expires_at = r.key("loginExpiresAt").as_deref().and_then(iso_seconds);
    } else if r.exit == Some(124) {
        s.state = unknown("the status command timed out");
    } else {
        // An older Claude without `auth status`: the credential file (Linux)
        // or the account `.claude.json` keeps (macOS keeps the token in the
        // Keychain).
        s.source = Source::Files;
        let account = r.key("emailAddress");
        s.state = if r.files.iter().any(|f| f == "credentials") || account.is_some() {
            LoginState::SignedIn
        } else {
            LoginState::SignedOut
        };
        if s.state == LoginState::SignedIn {
            s.method = Some(Method::Subscription);
        }
    }
    // `.claude.json` fills in what the command left out.
    if s.state == LoginState::SignedIn && s.identity.is_none() {
        s.identity = r.key("emailAddress");
    }
    if s.state == LoginState::SignedIn && s.organization.is_none() {
        s.organization = r.key("organizationName");
    }
    s.env_fallback()
}

fn codex(r: Raw) -> LoginStatus {
    let mut s = LoginStatus::new(Harness::Codex, by_exit(r.exit), Source::Command, r.env.clone());
    if s.state != LoginState::SignedIn {
        return s;
    }
    let mode = r.key("method").or_else(|| r.key("auth_mode"));
    s.method = mode.map(|m| match m.to_ascii_lowercase().as_str() {
        "chatgpt" | "chatgptauthtokens" | "access_token" => Method::Subscription,
        "api_key" | "apikey" => Method::ApiKey,
        _ => Method::Other(m),
    });
    if s.method != Some(Method::ApiKey)
        && let Some(claims) = r.token.as_deref().and_then(jwt_payload)
    {
        s.identity = claims.get("email").and_then(Value::as_str).map(str::to_owned);
        s.plan = claims
            .pointer("/https:~1~1api.openai.com~1auth/chatgpt_plan_type")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    s
}

fn cursor(r: Raw, darwin: bool) -> LoginStatus {
    let identity = r.key("email");
    let state = if r.files.iter().any(|f| f == "credentials") {
        LoginState::SignedIn
    } else if darwin && identity.is_some() {
        unknown("the token may be in the Keychain")
    } else {
        LoginState::SignedOut
    };
    let mut s = LoginStatus::new(Harness::Cursor, state, Source::Files, r.env.clone());
    if s.state == LoginState::SignedIn {
        s.method = Some(Method::Subscription);
        s.identity = identity;
    }
    s.env_fallback()
}

fn copilot(r: Raw) -> LoginStatus {
    let login = r.key("login");
    let state = if login.is_some() || r.key("users").is_some() {
        LoginState::SignedIn
    } else {
        unknown("Copilot keeps its login in the system keyring")
    };
    let mut s = LoginStatus::new(Harness::Copilot, state, Source::Files, r.env.clone());
    if s.state == LoginState::SignedIn {
        s.method = Some(Method::Subscription);
        s.identity = login;
    }
    // The plan Copilot last fetched, kept while the keyring can't be read.
    s.plan = r.key("copilot_plan");
    s.env_fallback()
}

fn pi(r: Raw) -> LoginStatus {
    let provider = r.key("provider");
    let Some(provider) = provider else {
        return LoginStatus::new(Harness::Pi, LoginState::SignedOut, Source::Files, r.env.clone());
    };
    let state = match r.key("status").as_deref() {
        Some("ready") => LoginState::SignedIn,
        Some(_) if r.key("reason").as_deref() == Some("credentials_not_configured") => LoginState::SignedOut,
        Some(other) => unknown(&r.key("reason").unwrap_or_else(|| other.to_owned())),
        None if r.exit == Some(124) => unknown("the status command timed out"),
        None => unknown("`pi auth check` gave no answer (pi before 1.9?)"),
    };
    let mut s = LoginStatus::new(Harness::Pi, state, Source::Command, r.env.clone());
    s.method = r
        .key("authType")
        .or_else(|| r.providers.iter().find(|p| p.0 == provider).map(|p| p.1.clone()))
        .filter(|m| !m.is_empty())
        .map(|m| provider_method(&m));
    s.provider = Some(provider);
    s
}

fn opencode(r: Raw) -> LoginStatus {
    let active: Vec<&(String, String, bool)> = r.providers.iter().filter(|p| p.2).collect();
    let state = match r.key("store") {
        None => LoginState::SignedOut,
        Some(_) if active.is_empty() && r.key("email").is_none() => LoginState::SignedOut,
        Some(_) => LoginState::SignedIn,
    };
    let mut s = LoginStatus::new(Harness::Opencode, state, Source::Files, r.env.clone());
    if s.state == LoginState::SignedIn {
        s.method = active.first().map(|p| provider_method(&p.1));
        s.identity = r.key("email");
        let names: Vec<&str> = active.iter().map(|p| p.0.as_str()).collect();
        s.provider = (!names.is_empty()).then(|| names.join(", "));
    }
    s
}

fn antigravity(r: Raw) -> LoginStatus {
    let mut s = LoginStatus::new(
        Harness::Antigravity,
        by_exit(r.exit),
        Source::Command,
        r.env.clone(),
    );
    if let Some(line) = r.key("signed_in_as") {
        // "a@b.c (Google OAuth)."
        let line = line.trim().trim_end_matches('.');
        let (who, how) = match line.split_once(" (") {
            Some((who, how)) => (who, Some(how.trim_end_matches(')'))),
            None => (line, None),
        };
        s.identity = Some(who.to_owned()).filter(|w| !w.is_empty());
        s.method = how.map(|how| {
            let lower = how.to_ascii_lowercase();
            if lower.contains("oauth") || lower.contains("google account") {
                Method::Subscription
            } else if lower.contains("api key") {
                Method::ApiKey
            } else if lower.contains("vertex") || lower.contains("cloud") {
                Method::Cloud
            } else {
                Method::Other(how.to_owned())
            }
        });
        if s.state != LoginState::SignedIn && r.exit != Some(124) {
            s.state = LoginState::SignedIn;
        }
    }
    s.env_fallback()
}

fn vibe(r: Raw, darwin: bool) -> LoginStatus {
    let mechanism = r.key("mechanism");
    let has_oidc = r.files.iter().any(|f| f == "oidc");
    let has_api_key = r.files.iter().any(|f| f == "api_key");
    let org = r.key("organization_name");
    let plan = r.key("plan_name").map(|p| p.to_ascii_lowercase());
    let (state, method) = if has_oidc || mechanism.as_deref() == Some("oidc") {
        (LoginState::SignedIn, Some(Method::Subscription))
    } else if has_api_key || (mechanism.as_deref() == Some("api_key") && (org.is_some() || plan.is_some())) {
        (LoginState::SignedIn, Some(Method::ApiKey))
    } else if darwin && mechanism.as_deref() == Some("api_key") {
        (unknown("the key may be in the Keychain"), None)
    } else {
        (LoginState::SignedOut, None)
    };
    let mut s = LoginStatus::new(Harness::Vibe, state, Source::Files, r.env.clone());
    if s.state == LoginState::SignedIn {
        s.method = method;
        s.organization = org;
        s.plan = plan;
    }
    s.env_fallback()
}

/// A stored provider login's type: `oauth` → subscription, `api`/`api_key`
/// → API key (pi's and opencode's spellings, and opencode's labels).
fn provider_method(kind: &str) -> Method {
    match kind.to_ascii_lowercase().as_str() {
        "oauth" | "wellknown" => Method::Subscription,
        "api" | "api_key" | "apikey" | "api key" => Method::ApiKey,
        "env" => Method::Env,
        _ => Method::Other(kind.to_owned()),
    }
}

/// The claims of a JWT payload segment (base64url, padding optional).
fn jwt_payload(segment: &str) -> Option<Value> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(segment.trim().trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Seconds since the epoch of an RFC 3339 UTC time
/// (`2027-01-01T02:58:06.088Z`); `None` for anything else.
fn iso_seconds(s: &str) -> Option<i64> {
    let s = s.trim();
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    if s.len() < 20 || s.as_bytes().get(10) != Some(&b'T') {
        return None;
    }
    let (y, m, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hh, mm, ss) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let rest = &s[19..];
    let rest = rest
        .strip_prefix('.')
        .map_or(rest, |r| r.trim_start_matches(|c: char| c.is_ascii_digit()));
    let offset = match rest {
        "Z" | "z" => 0,
        tz if tz.len() == 6 && (tz.starts_with('+') || tz.starts_with('-')) => {
            let h: i64 = tz.get(1..3)?.parse().ok()?;
            let m: i64 = tz.get(4..6)?.parse().ok()?;
            let sign = if tz.starts_with('-') { -1 } else { 1 };
            sign * (h * 3600 + m * 60)
        }
        _ => return None,
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss - offset)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn one(out: &str, h: Harness) -> LoginStatus {
        parse(out).into_iter().find(|s| s.harness == h).unwrap()
    }

    #[test]
    fn times() {
        assert_eq!(iso_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_seconds("2027-01-01T02:58:06.088Z"), Some(1_798_772_286));
        assert_eq!(iso_seconds("2027-01-01T03:58:06+01:00"), Some(1_798_772_286));
        assert_eq!(iso_seconds("soon"), None);
    }

    #[test]
    fn claude_from_its_status_command() {
        let out = "O\tLinux\nX\tclaude-code\t0\nK\tclaude-code\tloggedIn\ttrue\nK\tclaude-code\tauthMethod\tclaude.ai\n\
                   K\tclaude-code\tapiProvider\tfirstParty\nK\tclaude-code\temail\ta@example.com\n\
                   K\tclaude-code\torgName\tAcme\nK\tclaude-code\tsubscriptionType\tmax\n\
                   K\tclaude-code\tloginExpiresAt\t2027-01-01T02:58:06.088Z\nF\tclaude-code\tcredentials\n";
        let s = one(out, Harness::Claude);
        assert_eq!(s.state, LoginState::SignedIn);
        assert_eq!(s.method, Some(Method::Subscription));
        assert_eq!(s.identity.as_deref(), Some("a@example.com"));
        assert_eq!(s.organization.as_deref(), Some("Acme"));
        assert_eq!(s.plan.as_deref(), Some("max"));
        assert_eq!(s.expires_at, Some(1_798_772_286));
        assert_eq!(s.source, Source::Command);

        let s = one(
            "X\tclaude-code\t1\nK\tclaude-code\tloggedIn\tfalse\nK\tclaude-code\tauthMethod\tnone\n",
            Harness::Claude,
        );
        assert_eq!((s.state, s.method), (LoginState::SignedOut, None));
        let out = "X\tclaude-code\t1\nK\tclaude-code\tloggedIn\tfalse\nE\tclaude-code\tANTHROPIC_API_KEY\n";
        let s = one(out, Harness::Claude);
        assert_eq!((s.state, s.method), (LoginState::SignedIn, Some(Method::Env)));
        assert_eq!(s.env_keys, ["ANTHROPIC_API_KEY"]);

        let out = "X\tclaude-code\t0\nK\tclaude-code\tloggedIn\ttrue\nK\tclaude-code\tauthMethod\tthird_party\nK\tclaude-code\tapiProvider\tbedrock\n";
        let s = one(out, Harness::Claude);
        assert_eq!(
            (s.method, s.provider.as_deref()),
            (Some(Method::Cloud), Some("bedrock"))
        );
    }

    #[test]
    fn older_claude_from_its_files() {
        let out = "X\tclaude-code\t1\nK\tclaude-code\temailAddress\ta@example.com\nK\tclaude-code\tbillingType\tstripe\n";
        let s = one(out, Harness::Claude);
        assert_eq!((s.state, s.source), (LoginState::SignedIn, Source::Files));
        assert_eq!(s.identity.as_deref(), Some("a@example.com"));
        let s = one("X\tclaude-code\t1\n", Harness::Claude);
        assert_eq!(s.state, LoginState::SignedOut);
    }

    #[test]
    fn codex_decodes_only_the_claims() {
        let claims =
            r#"{"email":"c@example.com","https://api.openai.com/auth":{"chatgpt_plan_type":"plus"}}"#;
        let seg = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        let out = format!(
            "X\tcodex\t0\nK\tcodex\tmethod\tchatgpt\nK\tcodex\tauth_mode\tchatgpt\nT\tcodex\t{seg}\n"
        );
        let s = one(&out, Harness::Codex);
        assert_eq!(s.state, LoginState::SignedIn);
        assert_eq!(s.method, Some(Method::Subscription));
        assert_eq!(s.identity.as_deref(), Some("c@example.com"));
        assert_eq!(s.plan.as_deref(), Some("plus"));
        let s = one("X\tcodex\t1\n", Harness::Codex);
        assert_eq!((s.state, s.method), (LoginState::SignedOut, None));
        let s = one("X\tcodex\t0\nK\tcodex\tmethod\tapi_key\n", Harness::Codex);
        assert_eq!(s.method, Some(Method::ApiKey));
        let s = one("X\tcodex\t124\n", Harness::Codex);
        assert!(matches!(s.state, LoginState::Unknown { .. }));
    }

    #[test]
    fn file_based_harnesses() {
        let s = one(
            "O\tLinux\nF\tcursor-agent\tcredentials\nK\tcursor-agent\temail\td@example.com\n",
            Harness::Cursor,
        );
        assert_eq!(
            (s.state, s.identity.as_deref()),
            (LoginState::SignedIn, Some("d@example.com"))
        );
        let s = one(
            "O\tLinux\nK\tcursor-agent\temail\td@example.com\n",
            Harness::Cursor,
        );
        assert_eq!(s.state, LoginState::SignedOut);
        let s = one(
            "O\tDarwin\nK\tcursor-agent\temail\td@example.com\n",
            Harness::Cursor,
        );
        assert!(matches!(s.state, LoginState::Unknown { .. }));

        let s = one(
            "K\tcopilot\tlogin\toctocat\nK\tcopilot\tusers\ttrue\nK\tcopilot\tcopilot_plan\tindividual\n",
            Harness::Copilot,
        );
        assert_eq!(s.state, LoginState::SignedIn);
        assert_eq!(
            (s.identity.as_deref(), s.plan.as_deref()),
            (Some("octocat"), Some("individual"))
        );
        let s = one("E\tcopilot\tGH_TOKEN\n", Harness::Copilot);
        assert_eq!((s.state, s.method), (LoginState::SignedIn, Some(Method::Env)));
        let s = one("K\tcopilot\tcopilot_plan\tindividual\n", Harness::Copilot);
        assert!(matches!(s.state, LoginState::Unknown { .. }));
        assert_eq!(s.plan.as_deref(), Some("individual"));
    }

    #[test]
    fn provider_harnesses() {
        let out = "P\tpi\tgithub-copilot\toauth\t\nP\tpi\topencode-go\tapi_key\t\nK\tpi\tprovider\topencode-go\n\
                   X\tpi\t0\nK\tpi\tstatus\tready\nK\tpi\tauthType\tapi_key\n";
        let s = one(out, Harness::Pi);
        assert_eq!(s.state, LoginState::SignedIn);
        assert_eq!(
            (s.method, s.provider.as_deref()),
            (Some(Method::ApiKey), Some("opencode-go"))
        );
        let out = "K\tpi\tprovider\tanthropic\nX\tpi\t1\nK\tpi\tstatus\tnot_ready\nK\tpi\treason\tcredentials_not_configured\n";
        assert_eq!(one(out, Harness::Pi).state, LoginState::SignedOut);
        assert_eq!(one("N\tpi\n", Harness::Pi).state, LoginState::NotInstalled);

        let out = "K\topencode\tstore\tdb\nP\topencode\tgithub-copilot\tOAuth\t\nP\topencode\topencode-go\tAPI key\t\n";
        let s = one(out, Harness::Opencode);
        assert_eq!(s.state, LoginState::SignedIn);
        assert_eq!(s.method, Some(Method::Subscription));
        assert_eq!(s.provider.as_deref(), Some("github-copilot, opencode-go"));
        assert_eq!(
            one("K\topencode\tstore\tdb\n", Harness::Opencode).state,
            LoginState::SignedOut
        );
        assert_eq!(
            one("E\topencode\tX\n", Harness::Opencode).state,
            LoginState::SignedOut
        );
    }

    #[test]
    fn antigravity_reads_its_status_line() {
        let out = "X\tantigravity\t0\nK\tantigravity\tsigned_in_as\te@example.com (Google OAuth).\n";
        let s = one(out, Harness::Antigravity);
        assert_eq!(s.state, LoginState::SignedIn);
        assert_eq!(s.identity.as_deref(), Some("e@example.com"));
        assert_eq!(s.method, Some(Method::Subscription));
        assert_eq!(
            one("X\tantigravity\t1\n", Harness::Antigravity).state,
            LoginState::SignedOut
        );
    }

    #[test]
    fn profile_scripts_leave_out_what_has_no_profiles() {
        let s = status_script(Some("work"));
        assert!(s.contains("CLAUDE_CONFIG_DIR=\"$HOME\"/.acc/a/claude-code/work"));
        assert!(!s.contains("h=antigravity"));
        assert!(!s.contains("h=opencode"));
        assert!(!s.contains("copilot-user-cache"));
        assert!(status_script(None).contains("h=antigravity"));
    }
}

// The scripts target POSIX hosts.
#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod sh_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// Planted in every fake credential; must never reach stdout.
    const CANARY: &str = "CANARY-sk-9f8e7d6c5b4a";

    fn home(tag: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("acc-accounts-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("bin")).unwrap();
        home
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A stub harness printing `out` and exiting with `code`.
    fn stub(home: &Path, name: &str, out: &str, code: i32) {
        let path = home.join("bin").join(name);
        write(
            &path,
            &format!("#!/bin/sh\ncat <<'ACC_EOF'\n{out}\nACC_EOF\nexit {code}\n"),
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Base tools the scripts use, linked into `tools/` so `PATH` holds
    /// them and the stubs but no real harness.
    const TOOLS: &[&str] = &[
        "awk", "sed", "grep", "head", "cut", "cat", "uname", "timeout", "mkdir", "ln", "rm", "ls",
        "basename", "dirname", "mv", "readlink", "find", "test", "sort", "chmod",
    ];

    pub(crate) fn run(home: &Path, script: &str) -> String {
        let tools = home.join("tools");
        if !tools.exists() {
            std::fs::create_dir_all(&tools).unwrap();
            for t in TOOLS {
                for dir in ["/usr/bin", "/bin"] {
                    let real = Path::new(dir).join(t);
                    if real.exists() {
                        let _ = std::os::unix::fs::symlink(&real, tools.join(t));
                        break;
                    }
                }
            }
        }
        let path = format!("{}:{}", home.join("bin").display(), tools.display());
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .env_clear()
            .env("PATH", path)
            .env("SHELL", "/nonexistent")
            .env("GH_TOKEN", CANARY)
            .env("HOME", home)
            .output()
            .expect("sh");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn every_harness_on_a_host_without_leaking_secrets() {
        let home = home("status");
        let h = &home;
        stub(
            h,
            "claude",
            &format!(
                "{{\n  \"loggedIn\": true,\n  \"authMethod\": \"claude.ai\",\n  \"apiProvider\": \"firstParty\",\n  \
                 \"email\": \"a@example.com\",\n  \"orgName\": \"Acme, Inc.\",\n  \"subscriptionType\": \"max\",\n  \
                 \"accessToken\": \"{CANARY}\"\n}}"
            ),
            0,
        );
        write(
            &h.join(".claude/.credentials.json"),
            &format!("{{\"claudeAiOauth\":{{\"accessToken\":\"{CANARY}\"}}}}"),
        );
        write(
            &h.join(".claude.json"),
            &format!(
                "{{\n  \"oauthAccount\": {{\n    \"emailAddress\": \"a@example.com\",\n    \"apiKey\": \"{CANARY}\"\n  }}\n}}"
            ),
        );

        stub(h, "codex", &format!("Logged in using an API key - {CANARY}"), 0);
        let claims = r#"{"email":"c@example.com","https://api.openai.com/auth":{"chatgpt_plan_type":"go"}}"#;
        let seg = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        write(
            &h.join(".codex/auth.json"),
            &format!(
                "{{\n  \"auth_mode\": \"chatgpt\",\n  \"OPENAI_API_KEY\": null,\n  \"tokens\": {{\n    \
                 \"id_token\": \"hdr.{seg}.{CANARY}\",\n    \"access_token\": \"{CANARY}\",\n    \"refresh_token\": \"{CANARY}\"\n  }}\n}}"
            ),
        );

        stub(h, "agent", "should not run", 0);
        write(
            &h.join(".config/cursor/auth.json"),
            &format!("{{\"accessToken\":\"{CANARY}\",\"refreshToken\":\"{CANARY}\"}}"),
        );
        write(
            &h.join(".cursor/cli-config.json"),
            &format!(
                "{{\n  \"authInfo\": {{\n    \"email\": \"d@example.com\",\n    \"authId\": \"{CANARY}\"\n  }}\n}}"
            ),
        );

        stub(h, "copilot", "should not run", 0);
        write(
            &h.join(".copilot/config.json"),
            "// comment\n{\n  \"lastLoggedInUser\": {\n    \"host\": \"https://github.com\",\n    \"login\": \"octocat\"\n  }\n}",
        );
        write(
            &h.join(".cache/copilot/copilot-user-cache.json"),
            "{\n  \"copilot_plan\": \"individual\"\n}",
        );

        stub(
            h,
            "pi",
            "{\"status\":\"ready\",\"provider\":\"opencode-go\",\"authType\":\"api_key\"}",
            0,
        );
        write(
            &h.join(".pi/agent/settings.json"),
            "{\n  \"defaultProvider\": \"opencode-go\"\n}",
        );
        write(
            &h.join(".pi/agent/auth.json"),
            &format!(
                "{{\n  \"opencode-go\": {{\n    \"type\": \"api_key\",\n    \"key\": \"{CANARY}\"\n  }}\n}}"
            ),
        );

        stub(h, "opencode", "should not run", 0);
        write(
            &h.join(".local/share/opencode/auth.json"),
            &format!(
                "{{\n  \"anthropic\": {{\n    \"type\": \"oauth\",\n    \"refresh\": \"{CANARY}\"\n  }}\n}}"
            ),
        );
        // No `agy`: not installed.
        stub(h, "vibe", "should not run", 0);
        write(
            &h.join(".vibe/auth_mechanism.json"),
            "{\"version\": 1, \"mechanism\": \"oidc\", \"source\": \"explicit\"}",
        );
        write(
            &h.join(".vibe/whoami_cache.json"),
            &format!(
                "{{\"oidc:v1:abc\":{{\"payload\":{{\"plan_name\":\"INDIVIDUAL\",\"organization_name\":\"Vibe Org\",\"api_key\":\"{CANARY}\"}}}}}}"
            ),
        );
        write(&h.join(".vibe/.env"), &format!("MISTRAL_API_KEY={CANARY}\n"));

        let out = run(h, &status_script(None));
        assert!(!out.contains(CANARY), "a secret reached stdout:\n{out}");
        let all = parse(&out);
        let get = |x: Harness| all.iter().find(|s| s.harness == x).unwrap();

        let c = get(Harness::Claude);
        assert_eq!(c.state, LoginState::SignedIn);
        assert_eq!(c.organization.as_deref(), Some("Acme, Inc."));
        assert_eq!(c.plan.as_deref(), Some("max"));
        let x = get(Harness::Codex);
        assert_eq!(
            (x.state.clone(), x.method.clone()),
            (LoginState::SignedIn, Some(Method::ApiKey))
        );
        let x = get(Harness::Cursor);
        assert_eq!(
            (x.state.clone(), x.identity.as_deref()),
            (LoginState::SignedIn, Some("d@example.com"))
        );
        let x = get(Harness::Copilot);
        assert_eq!(x.identity.as_deref(), Some("octocat"));
        assert_eq!(x.plan.as_deref(), Some("individual"));
        assert_eq!(x.env_keys, ["GH_TOKEN"]);
        let x = get(Harness::Pi);
        assert_eq!(
            (x.state.clone(), x.provider.as_deref()),
            (LoginState::SignedIn, Some("opencode-go"))
        );
        let x = get(Harness::Opencode);
        assert_eq!(x.state, LoginState::SignedIn);
        assert_eq!(x.provider.as_deref(), Some("anthropic"));
        assert_eq!(get(Harness::Antigravity).state, LoginState::NotInstalled);
        let x = get(Harness::Vibe);
        assert_eq!(
            (x.state.clone(), x.method.clone()),
            (LoginState::SignedIn, Some(Method::Subscription))
        );
        assert_eq!(x.organization.as_deref(), Some("Vibe Org"));
        assert_eq!(x.plan.as_deref(), Some("individual"));

        // Codex signed in with ChatGPT: identity and plan from the claims.
        stub(h, "codex", "Logged in using ChatGPT", 0);
        let out = run(h, &status_script(None));
        assert!(!out.contains(CANARY), "a secret reached stdout:\n{out}");
        let x = parse(&out)
            .into_iter()
            .find(|s| s.harness == Harness::Codex)
            .unwrap();
        assert_eq!(x.identity.as_deref(), Some("c@example.com"));
        assert_eq!(x.plan.as_deref(), Some("go"));

        // Inside a profile only that profile's files count.
        let out = run(h, &status_script(Some("work")));
        assert!(parse(&out).is_empty(), "no profile exists yet: {out}");
        std::fs::create_dir_all(h.join(".acc/a/claude-code/work")).unwrap();
        stub(h, "claude", "{\"loggedIn\": false}", 1);
        let out = run(h, &status_script(Some("work")));
        let all = parse(&out);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].state, LoginState::SignedOut);
        let _ = std::fs::remove_dir_all(&home);
    }
}
