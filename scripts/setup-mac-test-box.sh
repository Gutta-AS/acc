#!/usr/bin/env bash
# Prepare a macOS host (e.g. a Mac mini at home) as an ACC SSH conformance
# test box for subscription/OAuth-authenticated harnesses.
#
# Run as the dedicated non-admin test user (e.g. `acc-ci`), NOT your personal
# macOS user. Safe to re-run; it only updates CLIs and refreshes the daily
# LaunchAgent updater.
#
# Usage:
#   scripts/setup-mac-test-box.sh [--skip-install] [--no-launchd]

set -euo pipefail

SKIP_INSTALL=0
NO_LAUNCHD=0
for arg in "$@"; do
  case "$arg" in
    --skip-install) SKIP_INSTALL=1 ;;
    --no-launchd) NO_LAUNCHD=1 ;;
    -h|--help)
      sed -n '2,12p' "$0"
      exit 0
      ;;
    *)
      echo "unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

if [ "$(uname -s)" != "Darwin" ]; then
  echo "setup-mac-test-box.sh is for macOS (Darwin)." >&2
  exit 1
fi

echo "==> Checking prerequisites"
for cmd in git ssh-keygen; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "missing required tool: $cmd" >&2
    exit 1
  fi
done

if ! command -v node >/dev/null 2>&1 || ! command -v npm >/dev/null 2>&1; then
  echo "warning: node/npm not found on PATH; install via Homebrew (`brew install node`) or fnm before installing npm-distributed harnesses." >&2
fi

mkdir -p "$HOME/.ssh" "$HOME/Library/LaunchAgents" "$HOME/Library/Logs" "$HOME/.local/bin"
chmod 700 "$HOME/.ssh"

# Write a small updater script that both this setup and the daily LaunchAgent call.
UPDATER="$HOME/.local/bin/acc-update-harnesses.sh"
cat > "$UPDATER" <<'EOF'
#!/usr/bin/env bash
set -uo pipefail

# Load login shell PATH (Homebrew, fnm/nvm, ~/.local/bin, ~/.cursor/bin).
LOGIN_PATH=$("${SHELL:-/bin/zsh}" -lic 'printf "\n__PATH=%s\n" "$PATH"' </dev/null 2>/dev/null | sed -n 's/^__PATH=//p' | tail -n 1)
[ -n "$LOGIN_PATH" ] && export PATH="$LOGIN_PATH"
export PATH="$HOME/.local/bin:$HOME/.cursor/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

echo "=== $(date -u '+%Y-%m-%dT%H:%M:%SZ') updating harnesses ==="

if command -v npm >/dev/null 2>&1; then
  # pi and opencode were renamed on npm. The old packages own the same `pi` and
  # `opencode` commands, so npm refuses to install the new ones beside them.
  for old in @mariozechner/pi-coding-agent opencode-ai; do
    if npm ls -g --depth=0 "$old" >/dev/null 2>&1; then
      echo "-> npm uninstall -g $old"
      npm uninstall -g "$old" || echo "warn: failed to remove $old"
    fi
  done
  for pkg in \
    @anthropic-ai/claude-code \
    @openai/codex \
    @earendil-works/pi-coding-agent \
    @opencode/cli \
    @github/copilot
  do
    echo "-> npm install -g ${pkg}@latest"
    npm install -g "${pkg}@latest" || echo "warn: failed to update $pkg"
  done
fi

if command -v brew >/dev/null 2>&1; then
  for formula in codex opencode; do
    if brew list --formula "$formula" >/dev/null 2>&1; then
      echo "-> brew upgrade $formula"
      brew upgrade "$formula" || true
    fi
  done
fi

if command -v agent >/dev/null 2>&1 || command -v build >/dev/null 2>&1; then
  echo "-> updating Cursor / Grok Build CLI"
  curl -fsSL https://cursor.com/install | bash || echo "warn: cursor update failed"
fi

if command -v agy >/dev/null 2>&1; then
  echo "-> agy version: $(agy --version 2>/dev/null || echo unknown)"
fi

echo "=== done ==="
EOF
chmod +x "$UPDATER"

if [ "$SKIP_INSTALL" -eq 0 ]; then
  echo "==> Installing / updating harnesses"
  "$UPDATER"
fi

if [ "$NO_LAUNCHD" -eq 0 ]; then
  PLIST="$HOME/Library/LaunchAgents/com.acc.update-harnesses.plist"
  echo "==> Installing daily LaunchAgent ($PLIST, 05:30 local time)"
  cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.acc.update-harnesses</string>
  <key>ProgramArguments</key>
  <array>
    <string>$UPDATER</string>
  </array>
  <key>StartCalendarInterval</key>
  <dict>
    <key>Hour</key>
    <integer>5</integer>
    <key>Minute</key>
    <integer>30</integer>
  </dict>
  <key>StandardOutPath</key>
  <string>$HOME/Library/Logs/acc-update-harnesses.log</string>
  <key>StandardErrorPath</key>
  <string>$HOME/Library/Logs/acc-update-harnesses.log</string>
</dict>
</plist>
EOF
  launchctl bootout "gui/$(id -u)" "$PLIST" >/dev/null 2>&1 || true
  launchctl bootstrap "gui/$(id -u)" "$PLIST" 2>/dev/null || launchctl load -w "$PLIST" 2>/dev/null || true
fi

echo
echo "==> Host diagnostics"
echo "User:     $(whoami)"
echo "Hostname: $(hostname)"

if command -v tailscale >/dev/null 2>&1; then
  TS_IP=$(tailscale ip -4 2>/dev/null | head -n 1 || true)
  TS_DNS=$(tailscale status --json 2>/dev/null | sed -n 's/.*"DNSName": *"\([^"]*\)".*/\1/p' | head -n 1 | sed 's/\.$//' || true)
  echo "Tailscale: ${TS_DNS:-$TS_IP}"
else
  echo "Tailscale: not installed (recommended: brew install --cask tailscale)"
fi

if [ -f /etc/ssh/ssh_host_ed25519_key.pub ]; then
  FP=$(ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub | awk '{print $2}')
  echo "SSH host fingerprint (ed25519): $FP"
else
  echo "SSH host key: /etc/ssh/ssh_host_ed25519_key.pub not found (enable System Settings -> General -> Sharing -> Remote Login)"
fi

echo
echo "==> macOS Keychain check (important for Keychain-backed OAuth tokens like Claude Code)"
security show-keychain-info "$HOME/Library/Keychains/login.keychain-db" 2>&1 || true
echo "Tip: if a timeout is shown above, disable auto-lock for this dedicated test user:"
echo "  security set-keychain-settings ~/Library/Keychains/login.keychain-db"

echo
echo "==> Next steps (see docs/TEST_BOX.md)"
echo "  1. Enable Remote Login (SSH) in System Settings and disable sleep on power:"
echo "       sudo pmset -c sleep 0 displaysleep 10 autorestart 1"
echo "  2. Generate a dedicated CI SSH key on your workstation:"
echo "       acc ssh keygen --comment acc-conformance-ci --out-private acc-ci.key --out-public acc-ci.pub"
echo "     Append acc-ci.pub to ~/.ssh/authorized_keys on this Mac mini."
echo "  3. Sign in each subscription harness once on this Mac mini:"
echo "       acc accounts login <harness>   # or run each CLI's login command"
echo "       acc accounts"
echo "  4. Add GitHub repo secrets: ACC_CONFORMANCE_SSH_DEST, ACC_CONFORMANCE_SSH_KEY,"
echo "     ACC_CONFORMANCE_SSH_FINGERPRINT, TS_OAUTH_CLIENT_ID, TS_OAUTH_SECRET."
