# Setting up a Mac mini SSH test box for subscription harnesses

ACC's nightly conformance workflow (`.github/workflows/harness-conformance.yml`) includes a
`remote-box` job that drives real harnesses over SSH — with nothing ACC-specific installed on the
host. A Mac mini at home is ideal for subscription/OAuth-logged-in harnesses (`claude`, `codex`,
`cursor`, `copilot`, `pi`, `opencode`, `agy`) and also exercises real macOS Seatbelt (`sandbox-exec`)
confinement.

## 1. Create an isolated macOS user

Create a dedicated **Standard** (non-admin) macOS user, e.g. `acc-ci`, so conformance runs never
touch your personal files, repos, or credentials.

On the Mac mini (once, as an admin):
- Enable **System Settings → General → Sharing → Remote Login** (restrict access to `acc-ci` and
  your admin user).
- Prevent sleep while on AC power and auto-restart after power loss:
  ```sh
  sudo pmset -c sleep 0 displaysleep 10 autorestart 1
  ```

## 2. Join Tailscale (no open home router ports)

Install Tailscale on the Mac mini and tag it `tag:acc-testbox`. In your Tailscale ACL policy, grant
ephemeral CI runners (`tag:ci`) **only** TCP port 22 to the test box:

```jsonc
{
  "tagOwners": {
    "tag:ci": ["autogroup:admin"],
    "tag:acc-testbox": ["autogroup:admin"]
  },
  "acls": [
    {
      "action": "accept",
      "src": ["tag:ci"],
      "dst": ["tag:acc-testbox:22"]
    }
  ]
}
```

Create a Tailscale **OAuth client** with `devices:core` (write) permission scoped to `tag:ci` and
save its client ID and secret for Step 5.

## 3. Run the Mac mini bootstrap script

Signed in as `acc-ci` on the Mac mini:

```sh
bash scripts/setup-mac-test-box.sh
```

This installs/updates the harness CLIs, adds a daily LaunchAgent
(`~/Library/LaunchAgents/com.acc.update-harnesses.plist`) that updates installed harnesses at
05:30 before the 06:00 UTC conformance run, and prints the Mac mini's ed25519 SSH host key
fingerprint (`SHA256:...`).

## 4. Sign in harnesses & prevent Keychain auto-lock

Sign in each harness you want tested on the Mac mini (using `acc accounts login <harness>` or each
CLI's own login command), then verify:

```sh
acc doctor
acc accounts
```

> **macOS Keychain note:** Harnesses that keep OAuth tokens in the macOS login keychain (such as
> Claude Code) will fail over headless SSH if `login.keychain-db` auto-locks. For the dedicated
> `acc-ci` user, disable the keychain auto-lock timeout so the unlocked keychain stays readable to
> SSH sessions:
> ```sh
> security set-keychain-settings ~/Library/Keychains/login.keychain-db
> ```
> After a reboot, log into `acc-ci` once (or enable automatic login for `acc-ci`) so the keychain
> unlocks, or re-unlock it over SSH with `security unlock-keychain ~/Library/Keychains/login.keychain-db`.

## 5. Generate a dedicated SSH key & add GitHub secrets

Generate a key pair for GitHub Actions:

```sh
acc ssh keygen --comment acc-conformance-ci --out-private acc-ci.key --out-public acc-ci.pub
```

Append `acc-ci.pub` to `~acc-ci/.ssh/authorized_keys` (mode `0600`) on the Mac mini.

Then add these repository secrets in GitHub (**Settings → Secrets and variables → Actions**):

| Secret | Required | Value |
|---|---|---|
| `ACC_CONFORMANCE_SSH_DEST` | yes | `acc-ci@<mac-mini-tailscale-name>` (or `acc-ci@host:port`) |
| `ACC_CONFORMANCE_SSH_KEY` | yes | Contents of `acc-ci.key` |
| `ACC_CONFORMANCE_SSH_FINGERPRINT` | recommended | `SHA256:...` printed by `setup-mac-test-box.sh` |
| `TS_OAUTH_CLIENT_ID` | for Tailscale | Tailscale OAuth client ID (`tag:ci`) |
| `TS_OAUTH_SECRET` | for Tailscale | Tailscale OAuth client secret |
| `ACC_CONFORMANCE_REMOTE_HARNESSES` | optional | Comma-separated subset, e.g. `claude,codex,agy` (defaults to `--all`) |

## 6. Smoke-test from your laptop and from GitHub Actions

First verify from your laptop over SSH:

```sh
acc doctor --ssh acc-ci@<mac-mini> --identity acc-ci.key --fingerprint SHA256:...
acc accounts --ssh acc-ci@<mac-mini> --identity acc-ci.key --fingerprint SHA256:...
acc test --all --tier quick --strict --ssh acc-ci@<mac-mini> --identity acc-ci.key --fingerprint SHA256:...
```

Then run **Actions → Harness Conformance → Run workflow** (`tier: quick`). On scheduled runs:
- If a harness's OAuth token expires (`acc accounts` reports `signed_out`), the workflow opens/updates
  a separate **`Test box auth expired: <harness>`** issue instead of disguising it as a driver bug.
- If a scenario fails or emits `Event::Unrecognized` under `--strict`, the workflow uploads the full
  wire recording bundle (`in.ndjson`, `out.ndjson`, `err.txt`, `events.ndjson`, `unrecognized.ndjson`,
  `doctor-remote.json`, `accounts-remote.json`, `report-remote.json`) and opens/updates a
  **`Harness conformance regression: remote-box`** issue.
