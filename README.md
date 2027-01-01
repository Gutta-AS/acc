# ACC: Agent Control Core

One embeddable Rust core that **controls, observes and configures** the major CLI agent harnesses:
Claude Code, Codex, Cursor Agent, Copilot CLI, pi, opencode, Google Antigravity CLI and Mistral Vibe.

It ships as a native library for iOS and Android (UniFFI → Swift/Kotlin), the browser and Node
(wasm-bindgen), Node servers with the SSH transport (napi), and desktop (plain Rust). It needs **nothing installed on the hosts** it controls:
everything runs over an SSH exec channel using the harnesses' own headless protocols and standard
POSIX tools.

> Status: drivers for all eight harnesses (Claude Code stream-json, Codex app-server, ACP for Cursor, Antigravity,
> Copilot, opencode and Mistral Vibe, pi RPC), detached sessions with replay and multi-client attach, and the
> Swift/Kotlin surface for all of it. Used by [Sessh](https://github.com/lum1n/sessh-swift) to
> drive agents natively from iOS.

ACC only knows the sessions it starts. Harness TUIs a user started themselves (in a terminal, or a
tmux, zellij, screen or Rex pane) are the job of observer, a separate library in its own
repository, built on ACC: it finds them, follows them, co-drives their panes and takes them over
into ordinary ACC sessions.

## Workspace

| Crate | What it is |
|---|---|
| `crates/acc-core` | Sans-IO core: harness catalogue, drivers, event stream, commands/options, live sessions (`live`) and detached sessions (`session`: launch, attach with replay, transcript, permissions, snapshots), typed items and diffs, detached-session and fan-in scripts, and across harnesses: one permission policy, a git worktree per session, per-turn checkpoints of the files with rewind, handoff to another harness, usage added up per account and day, and host-side events while no client is connected. Feature `drivers` (default) is the driver side; without it the crate is the host side alone (harness catalogue, detached-session scripts, sandboxing, worktrees, watch), for embedders that provision workspaces but never drive an agent |
| `crates/acc-loadout` | Skills and MCP servers in every harness's own places (sans-IO scripts and pure functions, depends on `acc-core`). `acc-ffi` and `acc-wasm` include it by default; `--no-default-features` leaves it out |
| `crates/acc-accounts` | Accounts for every harness: whether each one on a host is signed in, as whom and on which plan (offline, no secrets printed), signing in and out with the harness's own commands, and account profiles (`~/.acc/a/<harness>/<name>`) that a session runs under with `LaunchRequest::account` and moves between with `Command::SwitchAccount`. Sans-IO scripts and pure functions like `acc-loadout`; `acc-ffi` and `acc-wasm` include it by default (feature `accounts`) |
| `crates/acc-ssh` | Daemonless SSH transport (pure-Rust russh): run any driver on a host over plain SSH, surviving dropped connections; `generate_key` for a key of the embedder's own, and `Host::local` (feature `local`) for this machine's sessions with `sh` instead of SSH. Feature `drivers` (default) adds `Session`; without it the crate is `Host` and `Detached` alone |
| `crates/acc-flow` | Composable multi-agent workflow orchestration on top of `acc-core` (and optionally `acc-ssh`): recursive `Agent`, `Shell`, `Worktree`, `Retry`, `Merge`, `Sequence`, `Parallel`, `Map` (dynamic swarm fan-out), and `Gate` nodes. Sans-IO `FlowEngine` with snapshot/restore by default; optional `runner` feature drives workflows locally or over SSH |
| `crates/acc-sync` | Local-first reactive sync engine for ACC frontends: normalized `SyncState` across hosts, sessions, transcripts, attention inbox (permissions + flow gates), and `acc-flow` runs; ordered delta `Patch` log with `SubscriptionFilter`, offline `Outbox` with optimistic reconciliation, and WebSocket `ClientMsg`/`ServerMsg` wire protocol. Sans-IO by default; optional `ssh` feature adds `SyncEngine` driving real `acc-ssh` hosts |
| `crates/acc-deck` | Single-binary HTTP + WebSocket showcase control plane on top of `acc-sync`, `acc-flow`, and `acc-ssh` serving an embedded 3-tab web UI (Sessions & Inbox, Workflows with live Gate approvals, and blind Arena coding races) |
| `crates/acc-ffi` | UniFFI bindings for Swift and Kotlin (`staticlib` + `cdylib`): the live `Session`, SSH sessions, and the detached-session byte pump (`AccSession`, `AccFanIn` and the host scripts) |
| `crates/acc-wasm` | wasm-bindgen bindings for browsers and Node: the same objects and functions as `acc-ffi` except the SSH transport (a test keeps them in step), records as plain JS objects in the core's serde shapes, bytes as `Uint8Array` |
| `crates/acc-node` | napi bindings for Node servers: the SSH transport included (`SshHost`, `RemoteSession`, and `SshHost.local()` for this machine without a login), plus `generateKey` for a key of the server's own. Values in the core's serde shapes, as acc-wasm passes them; released as `acc-node-<version>-<platform>.tar.gz` |
| `crates/acc-cli` | `acc` command-line tool for hosts and spikes |

## Quick start

```sh
cargo test --workspace

# What can ACC drive on this machine?
cargo run -q -p acc-cli -- doctor

# Which harnesses are signed in, here or on a host?
cargo run -q -p acc-cli -- accounts
cargo run -q -p acc-cli -- accounts --ssh user@host

# Start Claude Code detached on a host, nothing installed there:
cargo run -q -p acc-cli -- script launch claude s1 ~/project | ssh host sh
cargo run -q -p acc-cli -- script attach s1 | ssh host sh      # follow output
cargo run -q -p acc-cli -- script status s1 | ssh host sh

# Swift package for iOS (macOS + Xcode): bindings/swift with AccFFI.xcframework
scripts/build-xcframework.sh

# Swift / Kotlin bindings
cargo build -p acc-ffi --release
cargo run -p acc-ffi --features bindgen --bin uniffi-bindgen -- \
  generate --library target/release/libacc_ffi.so --language swift --language kotlin --out-dir bindings

# JS bindings (browser: --target web)
cargo build -p acc-wasm --release --target wasm32-unknown-unknown
wasm-bindgen --target nodejs --out-dir bindings/node target/wasm32-unknown-unknown/release/acc_wasm.wasm

# Node addon with the SSH transport (Linux, macOS; Node 20+)
(cd crates/acc-node && npm run build)    # acc.<platform>-<arch>.node next to index.js
```

From Swift, a session is a few calls; the app moves the bytes (see `docs/ARCHITECTURE.md`, Bindings):

```swift
let session = try Session(config: SessionConfig(harness: .claude, cwd: "/home/me/project", opening: .new))
channel.exec(session.launchSpec())            // your SSH channel or pipe
channel.write(session.start())
channel.onData { bytes in
    let got = session.receive(bytes: bytes, nowMs: nowMs())
    channel.write(got.transmit)
    for event in got.events { ui.apply(event) }
}
channel.write(try session.send(command: .prompt(text: "hi", attachments: [])))
```

Or let the library do the SSH too (pure Rust, nothing installed on the host). Sessions survive the
phone dropping off the network or being suspended, and any client can rejoin them:

```swift
let host = try SshHost(config: SshConfig(host: "devbox", port: 22, user: "me",
    auth: .privateKey(key: pem, passphrase: nil), hostKey: .fingerprints(fingerprints: [pinned])))
let session = try await host.launchSession(id: "s1", config: SessionConfig(
    harness: .claude, cwd: "/home/me/project", opening: .new))
try await session.send(command: .prompt(text: "hi", attachments: []))
while true { for event in try await session.nextEvents() { ui.apply(event) } }
```

## Try it by hand

Everything below runs in a plain terminal. Install the CLI once:

```sh
cargo install --path crates/acc-cli    # puts `acc` in ~/.cargo/bin
acc doctor                             # harnesses found here, their versions and sign-in
```

**Drive a harness.** `acc run <harness> [dir]` starts it headlessly through its ACC driver
(`claude`, `codex`, `pi`, `cursor`, `copilot`, `opencode`, `agy`, `vibe`). Type prompts; events print as
readable lines (`--json` prints the raw event stream, `--program PATH` runs another binary than
the one on `PATH`). `:help` lists the commands: `:answer allow` for a permission prompt,
`:interrupt`, `:compact`, `:new`, `:fork`, `:refresh`, `:set model <m>` (or `effort`, `mode`,
`permission`), `:invoke <name>`, `:login <method-id>` (an ACP agent's sign-in), `:commands`,
`:options`. A prompt typed while a turn runs is sent at once; harnesses that can be steered add it
to that turn (see docs/ARCHITECTURE.md, Steering). Ctrl-D ends the session after the current turn.

The launch takes what an app's launch request does: `--permission` (Claude permission mode, Codex
profile or approval policy, Cursor `yolo`, opencode `auto`, Copilot `allow_all`), `--agent` (a
Copilot persona), `--system-prompt TEXT` (appended to the harness's own),
`--deny-instead-of-prompting` (Claude denies tool calls that would wait on a prompt),
`--ask-for-plan` (asks the agent to keep a to-do list; its progress, such as `3/7 · step`, shows
beside the state), `--account NAME` (an account profile, see below) and `--worktree NAME`, which
runs it in git worktree `~/.acc/w/NAME` on branch `acc/NAME`, made from the directory's
repository (or reused). `acc decode <harness>` reads a harness's output, such as a
session log, on stdin and prints its events as NDJSON.

```sh
acc run claude ~/project
echo "Reply with: hello from acc" | acc run claude .    # one-shot smoke test
acc run codex . --model gpt-5.5 --json --record ./rec   # record raw wire logs + events
acc run claude . --worktree fix-login --permission acceptEdits --system-prompt "Be terse."
acc decode agy < out.ndjson
```

**Accounts.** `acc accounts` shows which harnesses are signed in, as whom and on which plan
(offline, no secrets printed; `--ssh` for a host). `acc accounts login <harness>` and `logout` run
the harness's own sign-in (`--headless` for a device code or URL to open elsewhere). An account
profile is a second login for a harness: `acc accounts profile add <harness> <name>` makes
`~/.acc/a/<harness>/<name>`, `--profile NAME` signs it in, and `acc run <harness> --account NAME`
runs under it. `acc accounts help` lists the rest.

```sh
acc accounts profile add claude work
acc accounts login claude --profile work
acc run claude ~/project --account work
```

**Full CLI surface (local or `--ssh`).** Every ACC subsystem is available from `acc`:
`acc sessions` (list, status, stop, kill, remove, prune, revive, logs, send, snapshot, transcript, tui),
`acc accounts` (sign-in status, login, logout, account profiles), `acc worktree` (add, diff, merge, discard),
`acc checkpoint` (list, diff, restore, prune), `acc watch` (start, events), `acc policy` (sync, test),
`acc skills` & `acc mcp` (`acc-loadout`), `acc usage` (rollup), `acc fan-in`, `acc ssh` (keygen, exec),
`acc decode <harness>`, and `acc script`.

**Test harnesses for regressions (`acc test`).** Runs host-side checks (`--tier host`, zero LLM
calls) and live per-harness conformance suites (`quick`, `standard`, `full`) through the real
`Session` stack, saving full wire recordings (`in.ndjson`, `out.ndjson`, `err.txt`, `events.ndjson`,
`unrecognized.ndjson`, `spec.json`, `transcript.json`) on failure:

```sh
acc test --list                                         # list all host & harness scenarios
acc test --tier host                                    # fast offline host checks
acc test --all --tier quick --strict                    # smoke test every installed harness
acc test codex pi opencode agy --tier full --record-dir ./failures
```

**Race harnesses head-to-head (`acc race`).** Run multiple `(harness, model)` entries concurrently
on the same task in isolated git worktrees, optionally verify each worktree with `--verify`, capture
diffs + full wire recordings into a portable bundle (`race.json`), retry failures, and merge the
winner. Add `--blind` to shuffle slot labels (`A..Z`) and redact model/harness/cost until `reveal`
or `pick`.

```sh
acc race run . -e claude:opus -e codex:gpt-6.3-astra -e vibe:mistral-large-4 \
  --sandbox --blind --verify "cargo test" --out ./race-out \
  --prompt "Refactor the retry loop and add tests"
acc race retry ./race-out                              # re-run only failed/timed-out entries
acc race status ./race-out                             # blind summary (or --json)
acc race reveal ./race-out                             # reveal models, timing and cost
acc race pick ./race-out A --squash --discard-others   # merge winner & clean up the rest
```

**Compose multi-agent workflows (`acc flow`).** Chain heterogeneous models and harnesses (`Sequence`, `Parallel`, dynamic `Map` swarms over structured JSON output, `Shell`, and `Gate` approvals) from a YAML/JSON spec or the `acc-flow` Rust combinator API, with isolated per-worker worktrees, retries, and sequential merge/squash integration:

```sh
acc flow init plan-decompose-swarm -o workflow.yaml     # Claude plans -> Antigravity decomposes -> DeepSeek swarm
acc flow validate workflow.yaml
acc flow run workflow.yaml . -i task="Add OAuth2 PKCE" --dry-run
acc flow run workflow.yaml . -i task="Add OAuth2 PKCE" --out ./flow-out
acc flow status ./flow-out
```

**Interactive web control plane (`acc-deck`).** Single-binary HTTP + WebSocket showcase built on
`acc-sync`, `acc-flow`, and `acc-ssh`, serving a 3-tab UI for live Sessions & Inbox, Workflows
(including a zero-API-key demo flow with live Gate approvals, Retry, and Map fan-out), and blind
Arena bake-offs:

```sh
cargo run -p acc-deck                                   # http://127.0.0.1:7501
cargo run -p acc-deck -- --ssh me@devbox                # sync remote SSH hosts alongside localhost
```

**On another machine, over SSH.** Add `--ssh [user@]host[:port]` and the harness runs detached
on that host, with nothing installed there. Ending input (Ctrl-D) or losing the connection leaves
it running; `--attach` rejoins it from any machine and replays what you missed. Keys come from
the running ssh-agent (`SSH_AUTH_SOCK`), else `~/.ssh`; `--identity` names a key file. Host keys
are checked against `~/.ssh/known_hosts`; `--insecure` skips that check.

```sh
acc run claude ~/project --ssh me@devbox            # prints the id to rejoin with
acc ssh-sessions me@devbox                          # detached sessions on that host
acc run claude --ssh me@devbox --attach <id>        # rejoin, from the laptop or anywhere
acc ssh-sessions me@devbox --stop <id> --prune      # stop one, clean up ended ones
acc ssh-sessions me@devbox --revive <id>            # start an ended one again, resuming it
```

**Sandbox it.** `--sandbox` confines the harness with Seatbelt on macOS and bubblewrap on Linux,
chosen on the host at launch, locally and with `--ssh`. The agent can then write only its
directory (and the repository's git directory, so commits work), temporary directories, package
caches and the harness's own state, and can't read `~/.ssh` keys, `~/.aws` and other credentials;
`ssh-agent`, `gh` and the network keep working. `--sandbox read-only` makes the directory
read-only too, `--sandbox-write PATH` and `--sandbox-hide PATH` add paths, and
`--sandbox-show-credentials` leaves credentials readable. A host that can't sandbox (no `bwrap`,
or user namespaces blocked) still runs the harness, unconfined, and says so; `acc doctor` tells
you beforehand.

```sh
acc run claude ~/project --sandbox
acc run codex . --sandbox read-only --sandbox-write ~/scratch
```

**Resume a session.** `--resume <id>` continues a harness's own session headlessly (Claude
resumes per project, so run it from the session's directory). Quit the harness's TUI first if it
has the session open; observer lists the sessions on a machine and takes over a
running TUI for you.

```sh
acc run claude . --resume <session-id>
```

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the design and the decisions behind it.

## Driving a session from an app

The FFI is a byte pump: the app owns SSH and runs the scripts ACC hands it.

```swift
let session = try AccSession.launch(request: req, id: newSessionId(harness: .claude, entropy: random15),
                                    clientTag: "phone", nowMs: now)
_ = try ssh.run(session.takeLaunchExec()!)               // starts the harness detached, prints its PID
let feed = AccFanIn(entries: [AccFeedEntry(key: id, path: .sessionLog(id: id), offset: 0)])
ssh.stream(feed.exec()) { bytes in                        // one channel follows every session
  for line in feed.feed(bytes: bytes) {
    for update in session.feed(bytes: line.bytes, nowMs: now) { render(update) }
    let out = session.takeTransmit()                      // handshakes, replies the protocol requires
    if !out.isEmpty { ssh.run(session.inputExec(bytes: out)) }
  }
}
switch try session.command(command: .prompt(text: "fix the tests", attachments: [])) {
case .send(let bytes): ssh.run(session.inputExec(bytes: bytes))
case .relaunch(let request): /* e.g. Claude fork: start `request` as a new session */
}
```

Any client can join later with `AccSession.attach(specJson:clientTag:)` (specs come from
`listSessionsExec()`): the log is replayed through a fresh driver without re-answering anything,
then the session is live. Persist `session.snapshot()` and pass it to
`AccSession.restore(snapshot:specJson:)` after a relaunch to replay only what the log gained since.
`session.setEventJson(enabled: true)` also gives every update its event as the line `acc run --json`
prints (`AccUpdate.eventJson`), for clients that read ACC's event JSON themselves.
`LaunchRequest.labels` keeps notes of the app's own with the session (where it came from, say);
they are stored in `spec.json` and carried over to relaunches.

Apps that already ship a Rust static library should link `acc-ffi` into it (one `staticlib` crate
depending on both) rather than adding a second Rust library to the binary.

## License

MIT. See [LICENSE](LICENSE).
