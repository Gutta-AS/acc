# Architecture

## Goals and constraints

- Control, observe and configure **CLI/TUI** agent harnesses: Claude Code, Codex, Cursor Agent,
  Copilot CLI, pi, opencode, Antigravity CLI, Mistral Vibe. IDE integrations are out of scope for now.
- Embed natively on iOS and Android, and run on web and desktop. **Performance and stability** are
  the top criteria.
- **Install nothing on hosts.** A phone (for example an iOS SSH app embedding ACC) must be able to
  start, observe and control sessions over plain SSH.
- **Only sessions ACC starts.** Harness TUIs a user started themselves are the separate observer
  library's job (its own repository, built on ACC): it finds them, follows them, co-drives their
  panes and takes them over into ordinary ACC sessions. Nothing here knows about them.
- Usage data comes only from what each harness reports itself (tokens, cost, context, quota where
  available). ACC makes no calls to provider usage endpoints.

## Shape

```
            acc-core (Rust, sans-IO, no async runtime)
 ┌──────────────────────────────────────────────────────────────────┐
 │ harness   state (OSC 7501 vocabulary, ranked sources)   event     │
 │ command/options   driver trait   ndjson   exec                    │
 │ detached (FIFO + log scripts)    shell (quoting)                  │
 └──────────────┬──────────────────────────────┬────────────────────┘
                │ bytes                        │ bytes
   transports (outside the core): local process · acc-ssh (SSH exec channel
   to a detached FIFO/log, or `sh` on this machine)
                │
   bindings: acc-ffi (Swift, Kotlin) · acc-wasm (JS) · acc-node (Node) · acc-cli

acc-loadout and acc-accounts sit beside acc-core: skills and MCP config,
and sign-in and account profiles, still sans-IO. acc-ffi and acc-wasm
include them unless built with `--no-default-features`.
```

**Sans-IO.** Drivers are pure state machines: harness bytes in, `Event`s out; `Command`s in, bytes
out. The core never spawns, connects or sleeps, so it behaves identically on every platform and
every protocol is tested by replaying recorded sessions.

**Two sides.** The core has a host side and a driver side. The host side (`harness`, `detached`,
`sandbox`, `worktree`, `watch`, `shell`, `exec`, `state`) is what an embedder needs to provision
a workspace, launch a harness detached, confine it and read back what a host recorded, without
ever parsing what the harness said; it is always built. The driver side (the protocol drivers,
`session`, `live`, `policy`, `handoff`, `usage`) is behind the `drivers` feature, on by default.
Skills and MCP servers live in `acc-loadout` beside the core. `acc-ssh` mirrors the split: `Host`
and `Detached` are always there, `Session` needs `drivers`. A factory that provisions worktrees and
sandboxes in one process and drives agents in another builds each with only the side it uses; the
host side stays small enough to audit, and the boundary is the one a separate crate would get if
the split ever needs to be stronger than a feature.

## Driving harnesses

| Harness | Protocol |
|---|---|
| Claude Code | `-p --input-format stream-json --output-format stream-json` |
| Codex | `app-server` JSON-RPC |
| Cursor Agent | ACP (`agent acp`; Grok Build 2.x too) |
| Copilot CLI | ACP (`--acp`) |
| pi | `--mode rpc` |
| opencode | ACP (`opencode acp`) |
| Antigravity CLI | ACP (`agy acp`) |
| Mistral Vibe | ACP (`vibe-acp`) |

ACC drives whatever version is installed. `Harness::tested_versions` is the range each driver was
run against (live, or the recordings under `tests/fixtures`), and `parse_probe` grades each
installed harness as `Compat::{Tested, Newer, Older, Unknown}` so clients can warn: newer is
probably fine, older can lack a flag ACC passes. Unknown events are kept as `Event::Unrecognized`,
never fatal. Grok Build 2.x replaced Cursor's `agent` CLI and stays the Cursor harness: it takes
the same `agent [--model m] [--yolo|--auto-review] [--sandbox disabled] acp` (its documented
`grok agent stdio` is the same server), and the launch sets `GROK_DISABLE_AUTOUPDATER=1` (its
`--no-auto-update` flag would stop a legacy Cursor CLI from starting). `Harness::programs` are the
names `probe_script` looks for, first found wins (`agent`, `cursor-agent`, `grok`: a host can have
only `grok`, so a client launches the probed path through `Launcher::program`), and
`Harness::tested_versions_for` grades a `grok 2.x` version line against the Grok range rather than
Cursor's dated one. Signed out, Grok offers the `grok.com` login (`xai.api_key` with
`CURSOR_API_KEY` set; `cached_token` per its docs), and `session/new` blocks as `BlockKind::Auth`.
`Event::TurnCompleted` is the last event of a turn on every harness, after the state
the turn ended in.

**Session names.** `Event::TitleChanged` carries the harness's name for the session, and
`Session` keeps `SessionSpec::title` in step with it, over the launch title and the first-prompt
fallback. Copilot and Cursor name sessions themselves (ACP `session_info_update`). opencode
(2.0.14 to 2.2.4) names them too but never says so, so after a turn the ACP driver asks `session/list`
until it reports a name other than its `New session - <time>` placeholder. Codex and pi report
only names given with rename (`thread.name`, `sessionName`). Headless Claude names nothing on its
own, so with `ClaudeConfig::auto_title` (on for fresh untitled sessions) the driver sends
`generate_session_title` after the first prompt, as Claude's TUI does, and Claude saves the result
to its transcript. Claude's reply to `rename_session` doesn't carry the name, so the renaming
client follows it with `get_status`, whose `Session name` row every client reading the log adopts.
A rename made outside ACC (claude.ai, an IDE) still shows only at the next `get_status`.

**Interrupt.** `Command::Interrupt` always stops the turn that is running. Whether it also stops
background work the turn started (background shells, dev servers, background subagents) depends on the
harness. ACC sends the harness's own cancel and stops nothing else itself, so a client must not assume
either result:

| Harness | ACC sends | Background work after an interrupt |
|---|---|---|
| Claude | `control_request` `interrupt` | not confirmed by a recording |
| Codex | `turn/interrupt` for the current turn (a no-op when no turn is running) | not confirmed by a recording |
| pi | `abort` | not confirmed by a recording |
| Cursor | ACP `session/cancel` | not confirmed by a recording |
| Copilot | ACP `session/cancel` | keeps running: cancel stops only the active turn, and background tasks and shell commands go on (Copilot CLI 1.0.106+, ACP v2's foreground-only cancel) |
| opencode | ACP `session/cancel` | keeps running: cancel stops only the active turn, and a background subagent goes on, its open permission request included (recorded on 2.6.7) |
| Antigravity | ACP `session/cancel` | stopped: cancelling a prompt or closing the session stops its subagents and background tasks, such as dev servers (agy 1.5.10+; earlier versions left them running) |
| Mistral Vibe | ACP `session/cancel` | not confirmed by a recording |

A background subagent that keeps running stays `Running` in the transcript (see **Items**).

**Images.** `Command::Prompt` and `LaunchRequest` carry `Attachment`s: images inline as base64, so
nothing is copied to the host first and the bytes ride the same stdin path as text. Every
harness takes them in its prompt: Claude as Anthropic `image` content blocks, Codex as
`{"type":"image","url":"data:..."}` input items (0.128; upstream renames `url` to `image_url`),
ACP as `image` blocks when the agent advertised `promptCapabilities.image` (Cursor, Copilot and
opencode do; otherwise `DriverError::Unsupported`), pi as the prompt's `images`. Harnesses echo
the prompt into the session log, where a line over 16 MiB is dropped, so `validate_attachments`
rejects an image over 5 MiB or a prompt over 10 MiB (`DriverError::AttachmentRejected`); clients
resize first. Transcripts show a prompt's text, or `[image]` when it had none. The bytes never
come back in events: a user message with images carries ACC's `image::ImageRef`s in its
`ItemStarted` `native` as `{"images": [...]}` (media type, decoded size and SHA-256 when the bytes
were inline, the host path for Codex's `localImage`; Codex keeps its own item JSON and gains the
`images` key), so the client that sent the prompt matches its attachments by `sha256`. The
transcript's `Item` keeps them as `images` too (left out of the JSON when empty), so a restored
session still has them. Messages without images are unchanged.

**Relayed prompts.** `Command::Prompt { synthetic: true, .. }` (`Command::relayed`) marks text
the user didn't type: another session's output, a script, a fan-in. Claude gets the stream-json
user line with `isSynthetic: true`; from Claude Code 2.1.332 an unmarked mid-turn message counts
as the user's own instruction, permission decisions included. The other harnesses have no such
mark and get a plain prompt. The CLI's own synthetic messages stay out of the transcript, but
the echo of a relayed prompt shows as a user message (matched by text).

### ACP driver (Cursor, Copilot, opencode, Antigravity, Mistral Vibe)

`acc_core::acp::AcpDriver` speaks ACP protocol version 1 (schema 1.29, `@agentclientprotocol/sdk` 2.2.0). It
sends `initialize`, then opens the session itself (`session/new`, or `session/load` / `session/resume`
to resume), so transports write `Driver::poll_transmit()` after every `on_output`. Options come from
the agent's `configOptions` (categories `model`, `mode`, `thought_level`, Copilot's `allow_all`), with the
legacy `modes`/`models` fields and `session/set_mode`/`session/set_model` as fallback. Cursor's model and
permission (`--yolo` / `--auto-review`) are spawn flags, reported as `Apply::Restart`; opencode's
`auto` permission is enforced live in `AcpDriver` (`Apply::Live`), since `opencode acp` no longer
accepts `--auto`. Slash commands come from `available_commands_update`, plus ACC's static TUI catalogs
for Cursor and opencode (Rpc/Text where headless, else `Exec::Terminal`); rename uses `session/set_title`
and `/new` closes the old session (`session/close`) when the agent offers them. Form elicitations (`elicitation/create`, opencode's
question tool) are `BlockKind::Question` requests whose `native` carries the form's fields as
`questions`; `$/cancel_request` withdraws a waiting permission or question. A cost in a unit other
than dollars (Copilot's AI Credits) is `Usage::other_cost`, never summed with `cost_usd`. Request ids carry a per-client tag, and `Start::Attach` lets a second
client (or a reconnect) adopt a running agent from its log, reading other clients' responses by shape.
Recorded Copilot 1.0.95 and 1.0.127, opencode 1.18.35, Cursor 2026.10.01, Antigravity 1.5.25 and
1.5.31, and Mistral Vibe 3.2.7 sessions (and a signed-out Grok Build 2.0.21 handshake) under
`crates/acc-core/tests/fixtures/acp` are replayed in CI. `acc run <harness> [cwd]` drives any harness
through its driver for spikes, locally or detached on a host with `--ssh` (`acc acp` is the same for
ACP harnesses). A prompt sent before the driver has a session (`AcpDriver` before
`session/new` answers, `CodexDriver` before `thread/start`/`thread/resume` answers) is queued and
flushed once it does, rather than dropped with `DriverError::NotStarted`; Claude, pi and the rest of
ACP's commands have no such readiness gate.

`Command::Interrupt` sends `session/cancel`. What else it stops depends on the agent (see **Interrupt**
above): Copilot keeps background work running and Antigravity stops it. Tool calls the cancelled turn left open
are closed with it, and their later `tool_call_update`s update the item (and complete it again when final)
without moving the `RunState` back to `Working`. Antigravity 1.5.25 closes the cancelled call (`failed`)
before it replies `cancelled`, then reports it once more with its output: a final report on a finished
tool call after its turn ended completes the item again, and leaves the state alone too.

**Requests from background work.** A permission or question belongs to the turn, or to work that
outlives it: a background subagent's child session, or a job whose tool call returned already
(opencode's `rawOutput.metadata.jobID`). opencode 2.6.7 keeps the second kind open across `end_turn`,
later prompts and `session/cancel`, so the driver does too: the turn still completes, but the state
stays `Blocked` (unless the turn failed) until the request is answered or withdrawn, then goes to
`Waiting` or `Idle` when no turn runs. `Command::Interrupt` answers only the turn's own requests with
`cancelled` (and reports them `PermissionResolved`); decline a background one to refuse it. An agent
that stops the background work after all withdraws its requests with `$/cancel_request`, as opencode
does for the cancelled turn's own. Antigravity's requests are always the turn's, since it keeps the
prompt open for background work and a cancel stops it. Once the prompt that launched it is over,
opencode reports nothing else of a child, so when another client answers its request, the log shows
it only by opencode's next request (it asks one at a time); until then a client that replays
the log still offers it, and answering it there clears it.

**Steering.** A prompt sent while a turn runs joins that turn instead of opening another: it shows
as a user message, and the turn ends once, with one `Done`. Agents that advertise
`_meta.steering.supported` (opencode 2.2.7+, Copilot 1.0.125+) get it as `_session/steering`; one
answered `promptRequired` (the turn ended first) is sent as the next prompt. Antigravity advertises
nothing, but 1.5.31+ (by `agentInfo.version`) takes a second `session/prompt` into the running turn:
it answers the first one at once with a bare `end_turn`, and the second one's reply ends the turn.
The driver ignores the earlier reply, apart from any usage it carries. Other agents get a second
`session/prompt` and a turn of its own.

**Woken turns.** opencode 2.3.1+ and Antigravity 1.5.10+ run a turn on their own when a background
shell, task or subagent finishes after `session/prompt` has replied (opencode also moves a shell to
the background when its timeout runs out). The turn streams as ordinary `session/update`s, and its
permission requests reach `Blocked` as usual, but nothing ends it: no reply, no usage, no update (a
recorded opencode 2.3.2 session sent nothing for two minutes after one). Antigravity 1.5.15 keeps the
prompt open across wake-ups instead, except for daemon tasks such as dev servers. So a turn that no
prompt of this client's is waiting on ends with silence: once the agent has sent nothing for
`acp::WOKEN_TURN_QUIET_MS` (30 s) while no permission or question is pending, no tool call runs and
the agent has spoken since the last command, `Driver::on_quiet` completes it (`Done`,
`TurnCompleted`). A turn that goes on after all simply starts again. Drivers have no clock, so the
session layers measure the silence: `next_tick_ms()` says when to call `tick(now_ms)` (see
[Bindings](#bindings)). A turn another client prompted looks the same from here and ends the same
way; its late reply doesn't end it twice.

## Items

Every harness reports the same kinds of items (messages, reasoning, tool calls, commands, file
changes, subagent runs), each in its own JSON. A client never reads that JSON: each driver sends its
items through an `item::ItemFeed`, which merges the native frames of an item and emits
`Event::ItemStarted`, `ItemUpdated` and `ItemCompleted` with the item's whole `item::ItemDetail` so
far (a client replaces the detail it had, never merges), and `ItemCompleted` with its
`ItemStatus`. Where the harness times its items (Codex 0.166's `startedAtMs`/`completedAtMs`),
`ItemStarted` carries `started_at_ms` and `ItemCompleted` `completed_at_ms`, in epoch milliseconds;
elsewhere they are `None`. The transcript's `Item` keeps both (a later frame without a time
keeps the earlier one), so snapshots keep them, and `Item::duration_ms` gives the run time when
both ends are known. The detail is the same shape on every harness:

| Detail | Carries |
|---|---|
| `Text` | messages and reasoning; the content arrives only as `ItemDelta`s |
| `Tool` | `tool` (the harness's own name), `kind` (ACC's `ToolKind`: shell, edit, read, fetch, mcp, other), a one-line `title`, the tool's arguments as `input`, `output`, the `paths` it acts on, and a running call's latest status message as `progress` (Codex's `item/mcpToolCall/progress`; cleared when the call or its turn ends) |
| `Command` | `tool`, the command line, `cwd`, output and exit code |
| `FileChange` | `tool` and structured diffs (`FileDiff` with hunks) |
| `Subagent` | `tool`, agent type, task, child conversation id, status, report, model, and `background` |

The feed also settles what each harness says in its own words: the parent of a subagent's items,
whether an item failed, and message text a harness sends only with the completion. The native JSON
still rides along as `native`, for debugging and harness-specific UI, minus what would bloat every
event: a Codex `userMessage` loses its images' base64 data URLs (`url`, `image_url`), which its
`images` refs stand for. Anything else that reads a harness's items (a transcript file, say) uses
the same feed.

Beside items, the agent's to-do list arrives whole as `Event::Plan` (Codex's
`turn/plan/updated`, ACP's `plan` update or `plan_update`, Claude's `TodoWrite` call or `TaskCreate`/`TaskUpdate`
calls, which stay tool items too), Codex's thread goal as `Event::Goal` (`None` when cleared), and
Codex's aggregated diff of the turn as `Event::TurnDiff`; each replaces the one before. ACP
agents that take the `plan` client capability send plan operations instead: each `plan_update`
(entries or Markdown) arrives as an `Event::Plan` with its `id` and replaces only the plan with
that id, and `plan_removed` for a known id arrives as `Event::PlanRemoved`. A
subagent's plan carries its Subagent item as `parent` (Codex child threads, ACP child sessions,
`TodoWrite` inside an `Agent` call). Claude's task list is the session's, shared with its
subagents, so it is the main plan; the driver keeps it and sends the whole list after each call
whose result succeeded (the id comes back in `tool_use_result.task.id`). What has no common shape
yet passes through as `Event::Native`.

## Progress

`progress::Progress` answers "where is the agent?" from the same events, on every harness. It
keeps the main plan (latest wins; an empty list clears it), each running subagent's plan (dropped
when the subagent finishes), the goal, and `Activity`: turns begun, actions (tool calls, commands,
file changes, subagent runs) finished and failed, the newest running item of the main
conversation as a one-line label (a tool's `progress` message when it has one), when the running turn began, and when the session last did
anything, from which an embedder tells a stalled turn from a busy one. `counts()`, `percent()` and
`current_step()` (the first entry in progress, else the first pending) read the main plan. Both
`session::Session` and `live::Session` fold it after the transcript and hand it out as
`progress()`; it is part of the snapshot (version 4). Replayed history is dated by each item's own
times where the harness gives them, else the session's start, as usage is. `RunState::Working`'s
`progress` stays the harness's own signal; no driver sets it. The bindings expose `progress()`
with the derived counts, percent and current step (`AccProgress`, and `Progress::view` as JSON).

Most sessions keep no to-do list unless asked: `claude -p` (2.1.332) offers no to-do tool at all
unless `TaskCreate`/`TaskUpdate` are named in `--allowedTools`, and Codex writes a plan only for
some tasks. `LaunchRequest::ask_for_plan` asks (see the system prompt below); the activity half
works either way.

## Interactive commands

A TUI's interactive slash commands (pickers, dialogs) don't work headless: harnesses refuse them
or send them to the model as text. Drivers map them onto the protocol instead, so palette entries
describe what a client has to draw:

- `CommandEntry::input`: `Option { id }` makes `/model`, `/effort`, `/mode` (and Codex's and ACP's
  `/permissions`) a picker over `Driver::options`; invoking with the chosen value sets the option.
  `Choice` is a fixed list (Claude's output styles). Invoking a picker without a value is
  `DriverError::MissingArgument`, never text for the model.
- `Event::Panel`: the entry runs a protocol request and the driver answers with a dialog (sections
  of rows, each with actions). An action is just `Command::Invoke { name, args }`; afterwards the
  driver fetches the panel again. Panels answer only the client that asked.
- `Exec::Terminal`: nothing on the wire can run it (Claude's `/doctor`); clients open the
  harness's TUI with `tui_command`.
- Commands a TUI runs itself and never lists headless are re-created from protocol calls: Claude's
  `/plan [<description>]` is `set_permission_mode` into plan mode, the description sent as the first
  prompt once Claude confirms, and `get_plan` as a panel when already planning.

| Harness | Pickers | Panels | Permission / yolo |
|---|---|---|---|
| Claude | model, effort, mode (permission mode), output-style | mcp (reconnect, enable, disable), status, permissions, memory, hooks, plan (the session plan); reload-plugins | live `set_permission_mode` (`auto`, `dontAsk`, …) |
| Codex | model, effort, mode, permissions (profiles + `untrusted`/`on-request`/`never`) | mcp (reload, OAuth login), status, experimental (toggle) | profiles on next turn; approval policy at thread start / next turn |
| Cursor | `configOptions` plus spawn model/permission | none: ACP has no such requests; TUI builtins listed as Rpc/Text/Terminal | spawn `--yolo` / `--auto-review` (`Apply::Restart`) |
| Copilot | `configOptions` including `allow_all` | none | live `allow_all`; launch permission applied after `session/new` |
| opencode | `configOptions` plus live `auto` permission | none; injects `/compact` and other TUI stubs | live auto-approve in `AcpDriver` (`Apply::Live`) |
| pi | model, thinking | session, settings, fork, tree, copy; export | no harness gate (tools run freely; ACC `Policy` auto-answers extension dialogs) |

Slash palettes follow Claude's model: discover what the harness lists, upgrade interactive
entries to protocol/pickers/panels, inject known TUI builtins the protocol omits, and mark the
rest `Exec::Terminal`.

## Bindings

The bindings carry two session layers. `acc_core::live::Session` is for an app that owns a live byte
stream to the harness (a pipe, an SSH channel, `acc-ssh`): it picks the driver for a harness
(`SessionConfig { harness, cwd, opening: New | Resume | Attach, model, client_tag }`), stamps state
changes with the caller's clock, merges state the app saw elsewhere (`observe`), remembers the
harness's session id and keeps a `Transcript` of the items (`items`, `item`, `top_level_items`,
`children` in the bindings; items a turn left unfinished complete in the events too). It stays
sans-IO, so the app owns the transport:

```
spawn launch_spec() on the host  →  write start()
for each chunk read:  receive(bytes, now_ms) → { events, transmit }  →  write transmit
for each UI action:   send(command) → bytes  →  write them
when next_tick_ms():  tick(now_ms) → events   (ask again after every receive and send)
on EOF:               exited(code, now_ms)
```

`next_tick_ms()` is `None` unless the driver waits for the harness to fall silent (an ACP turn that
background work woke, see **Woken turns**); `AccSession` has the same pair for the detached layer,
and `acc-ssh`'s `RemoteSession::next_events` (so `acc-node` and the FFI's SSH transport) and `acc run`
tick by themselves.

| Binding | Crate | Types |
|---|---|---|
| Swift, Kotlin | `acc-ffi` (UniFFI 0.32) | Typed records and enums mirroring the core, items with their typed `AccItemDetail`; free-form JSON as strings (`input_json`, `native_json`, `payload_json`). `Event.UsageUpdated` / `QuotaUpdated` are the core's `Usage` / `Quota` events. |
| JS (browser, Node) | `acc-wasm` (wasm-bindgen) | Plain objects in the core's serde shape (snake_case, `type`-tagged), so they match `acc run --json`; bytes are `Uint8Array`; TypeScript declarations ship in the generated `.d.ts`. |
| Node servers | `acc-node` (napi) | The SSH transport only (`SshHost`, `RemoteSession`, `generateKey`); options are camelCase objects, the core's values plain objects in its serde shape as in `acc-wasm`; errors carry the `AccError` variant as `code`; declarations in `index.d.ts`. |

`acc-ffi` and `acc-wasm` also expose `DetachedSession` (the daemonless scripts below),
`tui_command` (opening a harness's own TUI for `Exec::Terminal` entries) and `shell_quote`. CI replays a recorded Claude
session through the real library from Swift (macOS), Kotlin (JVM), Python and Node.

The second layer is the detached-session byte pump over `acc_core::session::Session` (see
[Sessions](#sessions)): `AccSession` (launch, attach with replay, snapshot and restore, transcript,
permissions), `AccFanIn` (many logs on one channel) and the host scripts, where the app runs the scripts ACC hands it over its own channels. Both
bindings expose the same objects and functions under the same names; `acc-wasm/tests/parity.rs`
fails when they differ, except for the SSH transport objects below, which a browser can't use (no
raw sockets), and `AccSession::set_event_json`: it fills `AccUpdate::event_json` with each event as
the line `acc run --json` prints, for FFI clients that read ACC's event JSON themselves (off by
default; JS updates are that JSON already). In JS, records are plain objects and errors from this layer are `Error`s named
`AccError` whose `kind` is the FFI's `AccError` variant.

`acc-ffi` also carries the SSH transport (`acc-ssh`), so a phone app needs nothing else to drive a
host end to end. These calls do I/O and are `async` in Swift and `suspend` in Kotlin; they run on a
tokio runtime the library starts on first use (UniFFI's `tokio` support).

- `SshHost(config)`: password, private key or SSH agent; host keys pinned by fingerprint, read from
  `known_hosts`, or accepted for trust on first use (`hostKeyFingerprint()`). `connect`,
  `reconnect` (on returning to the foreground), `disconnect`, `exec`.
- `launchSession` / `attachSession` → `RemoteSession`: the core `Session` on a detached session
  (`nextEvents`, `send`, `stop`, `state`, `commands`, `options`). `listSessions`, `removeSession`.

Errors are typed (`Timeout` and `Disconnected` mean calling again retries; `HostKeyRejected` carries
the fingerprint to show). Kotlin needs `kotlinx-coroutines-core` for the suspend calls. A Rust test
drives this surface against a real sshd; the Swift, Kotlin and Python smoke tests call it
through the generated bindings.

`acc-node` carries the same `SshHost` and `RemoteSession` for Node servers (its calls return
promises), plus `SshHost.local()` (see `Host::local` below) and `generateKey`, an ed25519 key for
the server to log in with. It is released per platform as `acc-node-<version>-<platform>.tar.gz`;
CI runs its tests against a real sshd. On top of `launchSession` (a `SessionConfig`), Node has
`launch(id, request, clientTag)`, which takes a whole `LaunchRequest` in its serde shape and runs
it through `acc-ssh`'s `Session::launch_request` (the core's launch: permission, launcher, worktree,
sandbox and `require_sandbox`, system prompt, MCP servers, spend cap; a refused sandbox is
`SandboxUnavailable`), `addWorktree` (`worktree::add_script_with`), `probeSandbox`
(`Host::probe_sandbox`), and `SshConfig.proxy` for dialing through a SOCKS5 proxy
(`acc_ssh::Proxy::Socks5`; `remoteDns`, default true, has the proxy resolve the name, as
tailscaled's userspace proxy needs for MagicDNS names).

## Daemonless sessions

`acc_core::detached` generates host-side shell scripts: the harness runs under `nohup` with stdin on
a FIFO opened read-write (no EOF when a client leaves) and stdout appended to `out.ndjson`; stderr
goes to `err`, and for pi (whose stdout is strict JSONL and whose diagnostics go only to stderr,
`Protocol::stderr_in_log`) also to `out.ndjson` through `tee`, where the driver shows each non-JSON
line as a notice. Clients
attach with `tail -c +OFFSET -f` and write through a `mkdir` lock (FIFO writes are only atomic up to
512 bytes on macOS). Disconnects lose nothing, and several clients (desktop and phone) can share one
session.

Every client reads and writes the same layout under `~/.acc/s/<id>/`, whichever layer started the
session: `in` (FIFO), `out.ndjson`, `err` (and `errp`, the FIFO `tee` reads, for pi), `pid`, `boot`, `exit`, `spec.json` (one line, a
`session::SessionSpec`: harness, cwd, launch command, model, native id, title, labels, launcher),
`sent` (write ids already delivered), `lock`, and `events.ndjson`, `watch.pid` and `watch.tail`
while a follower runs (below). The status line is `alive <pid> <log bytes>`,
`exited <code|-> <log bytes>`, `interrupted <log bytes>` or `missing`; the list script prints one `S` line per session plus a
`J` line with its `spec.json`. Launches fail fast (`EXIT_NO_CWD`) when the directory is missing and
give up after `LAUNCH_WAIT_TICKS`; `attach_script` heartbeats on stderr and ends when the harness
does; `write_script` delivers a write whole and at most once per id; `input_script` and
`write_script` exit `EXIT_NOT_RUNNING` once the harness is gone.

**After a reboot.** The session folder outlasts a reboot, but the harness and its wrapper die without
writing `exit`. `boot` holds the host's boot id (`/proc/sys/kernel/random/boot_id`, on macOS
`sysctl kern.bootsessionuuid`, else `sysctl kern.boottime`) from when `pid` was written. A PID from
another boot, or one whose exit was recorded, never counts as running, so status, stop, kill, input
and write leave a process that reuses the PID alone. Such a session is `interrupted`. A marker that
differs is not taken for a reboot on its own word: `kern.boottime` moves when the clock is adjusted,
so markers written from it (by acc up to 0.5.0, and on the BSDs) stop matching while the harness runs
on. When the marker differs, the process named in `pid` is asked instead: one whose stdin is the
session's `in` is the harness, the session stays `alive`, and `boot` is rewritten. A process that
only reuses the PID doesn't hold that pipe. Nothing brings it back on its own: the embedder calls
`Session::revive(spec)` (core, `AccSession.revive` in ffi and wasm) or
`acc_ssh::Session::revive(host, id)` (`revive_session` in ffi, `reviveSession` in node). Revive
relaunches the same id from `spec.json` and resumes the harness's own session (`native_id`) with the
stored model, permission, system prompt, launcher, worktree, sandbox, title and labels. It fails with
`NotResumable` when the harness never reported its id, and with `EXIT_RUNNING` while it still runs.
A harness that no longer has the session answers the resume itself: an ACP agent's `session/load` or
`session/resume` fails with `-32002` (Antigravity from 1.5.15), the state turns `Error`, and
`Session::failure` (`failure` in ffi and wasm) says `SessionNotFound`. `Session::fresh_start(next)` then gives a
`LaunchRequest` for a new session of the same harness and settings, primed with the conversation like
a handoff. Ask the session that followed the earlier run, or was restored from its snapshot, because the
revived one starts reading after that run. A session lost while it runs is reported the same way:
`-32002` on `session/prompt`, `session/set_model`, `session/set_mode` or `session/set_config_option`
(Antigravity from 1.5.23; it used to say `-32602`) ends any turn, turns the state `Error` and sets
`SessionNotFound`, rather than showing a failed prompt or a rejected option.
The new run appends to the same log. The launch output's `L <bytes>` line tells the launching client
where its own run starts: `on_launched` moves `offset` there, so the new driver never matches the old
process's replies. Clients that followed the earlier run saw it exit, and they attach again.

**While no client is connected.** Any client can be away (a phone in the background, a closed
laptop, a shut browser tab). `Session::watch_exec(hook)` starts `watch::watch_script` on the host,
detached like the harness and with nothing installed: `tail -f` on the log through an `awk` program
that knows each protocol's markers. Claude's `can_use_tool` control requests and `result`, Codex's
approval and user-input requests, the main thread's `turn/completed` (a subagent's turn, whose
`rootTurnId` differs, isn't the session's) and final `error`, ACP's `session/request_permission`,
form `elicitation/create` (a URL one is declined at once), `stopReason` (`error` or another
end) and an error reply to `session/prompt` (a reply names only the id it answers, so the driver ends
the ids of its prompts, and of no other request, in `-prompt`), and pi's dialogs and the assistant's `message_end` with `stop` or `error`. Each
becomes one line of `events.ndjson` (`watch::HostEvent`: host time, `blocked` with
permission/question, `done`, `error`, `exited` with the code, a short detail such as the tool or
command, and the log offset at that moment). A reconnecting client reads them with `events_exec` or
a fan-in `SessionEvents` entry to catch up, then replays the log as usual. An embedder's
`watch::Hook` runs for every event: a command (`sh -c`, the event on stdin, `ACC_SESSION` and
`ACC_STATE` set) or a webhook posted with `curl` or `wget`. Delivering a notification from there is
the embedder's business. Running `watch_exec` again replaces the follower; it ends once the harness
has exited and its last lines are handled.

### SSH transport (`acc-ssh`)

`acc-ssh` runs those scripts over SSH with [russh](https://docs.rs/russh) (pure Rust, ring crypto, so
it builds for iOS and Android without OpenSSH or CMake; CI builds it for both). Three layers:

- `Host`: one connection, dialed lazily and redialed whenever it has dropped. Every script goes
  through `sh -c`, whatever the login shell (bash, zsh, fish), and launches pick up the `PATH` of the
  user's interactive login shell so nvm and Homebrew installs are found. Host keys are pinned by
  SHA-256 fingerprint, read from `known_hosts`, or accepted for trust on first use. Logins use a
  password, a private key, or an SSH agent (keys and certificates, tried in the agent's order; the
  agent is reached again on every redial).
- `Detached`: the bytes of one session. Reads track the exact log offset and resume there after any
  reconnect, so nothing is lost or repeated. The follower sends a one-byte heartbeat on stderr every
  second; a stream silent for longer than `Retry::stall` (a socket iOS froze in the background) is
  redialed rather than waited out. Writes are uploaded whole into a staging file before they reach the
  FIFO (a dropped upload never leaves half a JSON line) and carry an id, so a retry after a lost
  acknowledgement is not delivered twice. When the harness exits, readers drain the log and report
  the exit code.
- `Session`: the core's `acc_core::live::Session` (driver picked by harness, merged state, native
  session id) on a `Detached`: `send(Command)` and `next_events()`, writing the driver's replies
  itself and stamping state with the clock. A second client attaches from offset 0 and replays the
  session into a fresh core.

`Host::local()` (feature `local`) is this machine as the user running the process: the same
scripts run with `sh` instead of over SSH, so an embedder running where the agents do can list,
follow and drive sessions any client started there, without a login. Scripts get a login's
environment (`HOME`, `USER`, `PATH`, the locale), not the rest of the process's. `generate_key`
makes an ed25519 key pair (OpenSSH private key, `authorized_keys` line) for an embedder that logs
in with a key of its own.

CI drives a real OpenSSH server through a proxy that cuts and freezes connections mid-session.

## Sessions

`acc_core::session::Session` binds a driver to a detached session directory. `launch` writes
`spec.json` (harness, cwd, launch command, native id once known) next to the log, so any client can
list sessions (`detached::list_script`) and attach. Attaching replays `out.ndjson` through a fresh
driver while suppressing everything it would transmit, then sends only safe, repeatable queries
(`Driver::attach_handshake`), once per client: their answers land in the log too, so a reconnect
doesn't repeat them. `Session::snapshot` serializes everything a client has read (drivers included,
versioned by `SNAPSHOT_VERSION`) and `Session::restore` picks it up after a restart, replaying only
what the log gained since; a log shorter than the snapshot's offset means it was replaced, and the
session starts over from 0. Request ids carry a per-client tag, and drivers read other clients'
responses by shape, so several clients share one harness. Claude answers travel on stdin and never
reach the log, so the Claude driver resolves a permission from the tool's result instead; every
client, and every replay, sees it answered.

Every update carries a `replay` flag (history vs. live, for notifications) and the change it made to
the session's `Transcript`: items with accumulated text and their latest typed detail (see
[Items](#items)). `item::parse_unified` reads `git diff`. Commands a harness can only carry
out with a new process (Claude fork, a model Cursor takes at spawn) come back as
`Outbound::Relaunch`.

**Permission policy.** Every harness asks for approvals its own way, so `policy::Policy` is one
list of allow and deny rules for all of them: by tool (the harness's own name, or ACC's kinds
`shell`, `edit`, `read`, `fetch`, `mcp`), by a glob over the files the tool acts on (relative to the
session's directory), and by a command's start in whole words. Deny wins over allow, and an allow
rule never matches a command that chains others (`;`, `&&`, `|`, `$(...)`, redirects); a deny rule
matches any command in the chain. `Session::set_policy` checks every live approval (and those
waiting when it is set or when a replay ends, never history) against the request's tool call in
the transcript and its typed `detail` (the drivers build it with `ItemFeed::preview`, the item's
JSON with the request's merged over it; the harness's own parameters ride along as `native`, which
policy never reads), and answers a match with the option whose `PermissionOption::kind`
is `AllowOnce` (or `RejectOnce` / `RejectAlways`), followed by an `Event::Notice`. Drivers set
`kind` from each harness's decisions (ACP's option kinds, Claude's allow/deny, Codex's
accept/decline). Questions are always left to the user. One client per session should hold the
policy, or several answer the same request.

A rule with `read_only: true` matches only requests the harness itself marks read-only
(`PermissionRequested::read_only`). Copilot 1.0.127+ in manual mode asks before read-only shell
commands too (`ls`, `cat`, `git status`) and marks them with `_meta["github.com/copilot"].readOnly:
true` on `session/request_permission` (recorded); `{decision: allow, tool: shell, read_only: true}`
answers those and nothing else. Copilot would stop asking with
`clientCapabilities._meta["github.com/copilot"].approveReadOnlyShellCommands: true` on `initialize`
(recorded too), but ACC doesn't send it: whether they run is the policy's or the client's call. No
settings file can say read-only, so `merge_settings` skips such a rule.

**Who approved a tool call.** `event::Approval` says who decides whether a tool call runs without
asking: `ApprovedBy::Agent` (the harness's own reviewer let it through), `User` (it escalated: a
person answers its request) or `Policy` (ACC's policy answered), with the harness's `trigger` and
permission `mode` where it names them. Antigravity 1.5.25 advertises its auto review as
`agentCapabilities._meta.antigravity.autoReview` in `initialize` and, in `auto` and `accept-edits`
modes, attaches `_meta.antigravity.autoReview` (`{"decision": "escalated", "mode": "accept-edits",
"trigger": {"type": "default_fallback"}}`, recorded) to `tool_call`/`tool_call_update` and
`session/request_permission`. Once the capability is advertised (or when attached, with no `initialize`
of ours to read it from), the ACP driver reports it as `Event::ItemApproval` after the item starts,
once per change, and on `PermissionRequested::approval`. `Transcript` keeps the latest on
`Item::approval`; when the policy allows a request, the session reports `Policy` for its item and the
policy's notice says why the agent asked (`Allowed by policy: touch c.txt (escalated by the agent:
default_fallback)`). The recorded agy 1.5.25 sessions in `auto` sent no review on the calls it let
through, so `Agent` is read from any non-escalating decision (`approved`, `allowed`, ...) rather than
from a recording.

The same rules go into the harnesses' own settings, so they stop asking: `settings_read_script`,
then `merge_settings` (pure, reports rules a harness can't say) and `settings_write_script`. Claude
gets `permissions.allow`/`deny` in `.claude/settings.local.json` (`Bash(npm test:*)`,
`Edit(src/**)`), Codex `prefix_rule(...)` lines in `~/.codex/rules/default.rules` (commands only),
Cursor `Shell(...)`/`Read(...)`/`Write(...)` in `.cursor/cli.json`, and opencode `permission.bash`
patterns and `edit`/`webfetch` in `opencode.json` (left alone when it has comments), and Antigravity
`command(...)`/`read_file(...)`/`write_file(...)`/`read_url(*)` in `permissions.allow`/`deny` of
`~/.gemini/antigravity-cli/settings.json` (user-wide, so relative paths are made absolute against the
session's directory; agy weighs Deny > Ask > Allow, so an allowed rule leaves `permissions.ask`).
Copilot and pi have no rules file.

**System prompt.** `LaunchRequest::system_prompt` adds instructions to the harness's own system prompt (append
only; replacing it is not offered). Claude and pi get `--append-system-prompt`, Codex the thread's
`developerInstructions` (start, resume and fork), and ACP agents `systemPrompt` in `append` mode on
`session/new`, `load`, `resume` and `fork` when they advertise `sessionCapabilities.systemPrompt` (Antigravity
advertises `agentCapabilities._meta.antigravity.systemPrompt.append` instead). An ACP agent that advertises neither
(Cursor, Copilot, opencode) gets the text ahead of each new session's first prompt, wrapped in
`<system-prompt>…</system-prompt>`, with an `Event::Notice` saying so; the echoed and replayed user message shows
only what the user wrote. A loaded, resumed or forked session already has it in its history. The text is kept
in `spec.json` and carried over by revive, fork, restart and handoff.

**Asking for a plan.** `LaunchRequest::ask_for_plan` appends one sentence
(`progress::ASK_FOR_PLAN`) to the effective system prompt through the same channels, so the
agent keeps a to-do list for `Progress` to show. Claude also gets
`--allowedTools=TaskCreate,TaskUpdate,TaskList,TaskGet`, without which `-p` has no to-do tool. pi
has no to-do tool and is not asked. An ACP agent that can't take a system prompt opens without the
sentence and says so in an `Event::Notice`: the option never fails a launch by itself (a
`system_prompt` still does). Kept in `spec.json` and carried over like the system prompt.

**Session MCP servers.** `LaunchRequest::mcp_servers` adds MCP servers for one session, next to the
ones the harness has configured (which `acc-loadout` manages). Each is stdio (`command`, `args`, `env`) or
streamable HTTP (`url`, `headers`), exactly one of `command` and `url`. Claude gets one
`--mcp-config=~/.acc/s/<id>/mcp.json` argument (an HTTP server as `{"type": "http", url, headers}`): the launch
script reads that file's content from its stdin (`detached::SessionDir::launch_exec`, after one line of
`spec.json`) and writes it readable by the user only, in a session directory that is too, so no header or env
value is ever on a command line (the harness's `~` in a session-file argument is expanded by the launch, see
`shell::quote_arg`). Embedders must write the launch exec's `stdin`. HTTP servers also go to Codex (`url`,
`http_headers`), and to ACP agents that advertise `mcpCapabilities.http` in `initialize` (Antigravity 1.5.26
and later): the ACP driver checks it there, and fails the session (or refuses `/new` and fork with
`Unsupported`) when the agent doesn't, instead of dropping the server. pi's extension takes stdio servers only,
so a pi launch with an HTTP one fails with `Unsupported`. Stdio servers go everywhere:
Codex as `config` overrides (one `mcp_servers.<name>` key each, so the user's servers stay) on `thread/start`,
`resume` and `fork`, and ACP agents the list as `mcpServers` on `session/new`, `load`, `resume` and `fork`.
Antigravity (1.5.26 and later) loads these servers' tools lazily: the model calls them through one
`call_mcp_tool` tool (input `ServerName`, `ToolName`, `Arguments`), which ACC shows as a `Tool` item of kind
`mcp` named `mcp__<server>__<tool>` with the tool's own arguments as its input, in items and permission
requests alike. ACC doesn't ask for eager loading (`_meta.antigravity.eagerMcpServers`): an eager call is
named `mcp_<server>_<tool>`, which can't be split back when a name has an underscore, and carries an extra
`toolSummary` argument.
pi (0.99 and later) reads no per-launch MCP config, so it loads an extension that registers them for the session:
the launch script writes it to `~/.acc/pi/session-mcp.ts` (one file for every session), pi gets `-e` with that path
and the servers as JSON in `ACC_MCP_SERVERS`, and they are `direct`, so the model sees their tools without
searching. An older pi fails to load the extension and reports it. Names are 1-64 of
`A-Z a-z 0-9 _ -`. They are kept in `spec.json` and carried over by revive, fork, restart and handoff; without
any, nothing in the launch changes.

**Spend cap.** `LaunchRequest::spend_cap` (`{amount, unit}`) caps one session's spend with the harness's own
launch flag: Claude `--max-budget-usd` (unit `usd`) and Copilot `--max-ai-credits` (unit `credits`, the harness's
own credits, kept apart from dollars as `Usage::other_cost` does). A cap in a unit the harness doesn't count in,
and any other harness, is refused with `Unsupported`; an amount that isn't above zero is `InvalidSpendCap`.
The harness enforces it (Copilot counts earlier credits on resume and in subagents). It is kept in `spec.json`
and carried over by revive, fork and restart; a handoff leaves it behind unless the new harness counts in the same unit (none does today).

**Worktrees.** Several agents can work on one repository at once, each in a git worktree of its
own. `worktree::add_script(cwd, name, base)` (`worktree_add_exec` in the bindings; use the session
id as the name) makes `~/.acc/w/<name>` on branch `acc/<name>` from `base` (default `HEAD`) and
prints the directory matching `cwd` inside it, absolute, as ACP harnesses need. Launch there with
`LaunchRequest::worktree = name`; relaunches (fork, a restart-only model change) keep it, and adding
an existing worktree reuses it. The session then hands out `worktree_diff_exec` (commits, edits and
new files since the base, as `git diff` for `item::parse_unified`), `worktree_merge_exec(message,
squash)` (commits the worktree and merges or squashes it into the branch checked out in the
repository; on a conflict nothing is merged and it exits `EXIT_CONFLICT`; later diffs count from
the merge) and `worktree_discard_exec` (stops the harness, removes the worktree and its branch).
`~/.acc/w/<name>.meta` records the base, the repository and the branch. Only `git` is needed on
the host. `worktree::add_script_with(cwd, name, base, branch, fetch)` names the branch (default
`acc/<name>`; one that exists is checked out as it is), starts by default at the remote's default
branch (`origin`, else the first remote; `HEAD` in a repository without one), fetches the remote
first with `fetch`, and prints the branch on a second line (`worktree::parse_add`).

**Checkpoints.** With `LaunchRequest::checkpoints` (off by default; kept by revive, fork, restart and
handoff) the working tree is snapshotted at the edges of each turn, by `checkpoint`'s scripts. A
snapshot is a commit made with a temporary index, so the user's index, stash, branch and files are
untouched; it holds everything git doesn't ignore, except untracked files over 5 MB. It lives under
`refs/acc/cp/<session>/<seq>`, with one line of `checkpoints.ndjson` (`checkpoint::Checkpoint`) per
mark; an unchanged tree reuses the last commit, and the last 200 marks are kept. The launch starts a
follower on the host that takes a baseline and marks turns by the log's own markers, whoever started
them; a turn the harness's exit cut short is closed too. `input_exec` also takes a start, before
writing a prompt: that one is exact, and the only start ACP turns have, since prompts never appear in
the log. `checkpoint_list_exec`, `checkpoint_diff_exec(from, to)` and `checkpoint_restore_exec(seq)`
read and rewind them. A rewind changes files only (the branch and its commits stay, and the output
says whether it moved), keeps what it replaced as a `pre-rewind` checkpoint, and refuses while the
follower sees a turn running. Snapshots cover the whole repository: other sessions' and the user's
edits in the same checkout are in them too, which a worktree per session avoids. To match marks to
conversation items, compare `Checkpoint::log_offset` with `Item::log_offset`. Removing the session or
discarding its worktree removes its refs.

**Sandboxing.** `LaunchRequest::sandbox` confines the harness at launch, off unless asked
for. `sandbox::rules` resolves a `Sandbox` for one harness into `Rules`, kept in the launch
spec (`spec.json`), and the launch script renders them with `sandbox::argv_script`: the script
picks the mechanism from `uname` on the host when the session starts, so one spec works on a Mac
and on a Linux box reached over SSH, and nothing is installed. On Linux the harness runs under
`bwrap --ro-bind / /` with the writable paths bound back read-write, hidden directories under an
empty tmpfs and hidden files under `/dev/null`; there is no `--unshare-pid`, so the PID the
session records is `bwrap`'s and stopping it takes the harness down (`--die-with-parent`). On
macOS it runs under `sandbox-exec` with a Seatbelt profile whose paths are all `-D` parameters, so
nothing user-given is spliced into the profile text. Every path is resolved to its real location
on the host first (Seatbelt matches real paths; `bwrap` can't mount over a symlink), and on
Linux only paths that exist at launch can be bound. The default preset (`Preset::Workspace`)
reads the whole filesystem except credentials (`~/.ssh` but its `config` and `known_hosts`,
`~/.aws`, `~/.gnupg`, `~/.kube`, gcloud, Azure, Docker's `config.json`, `~/.netrc`,
`~/.git-credentials`, `~/.password-store`), and writes the working directory, the repository's
git directory (`git rev-parse --git-common-dir`, so commits from worktrees work), temporary
directories, package caches and the harness's own state (`sandbox::state_paths`: `~/.claude` and
`~/.claude.json`, `~/.codex`, `~/.cursor` and `~/.grok`, `~/.copilot`, `~/.pi`, opencode's XDG directories).
A session under an account profile (`LaunchRequest::account`) can also write that profile's
directory, `~/.acc/a/<harness>/<name>`, where its login lives. The harness's own credentials stay
readable, as they must for it to sign in; only credentials of other tools are hidden. Credential
environment variables (`ANTHROPIC_API_KEY`, `GH_TOKEN`, ...) pass through unchanged.
`ssh-agent` and `gh` keep working, so agents can still push and open PRs, and the network stays
on. `Preset::ReadOnly` drops the workspace. Seatbelt can't nest, so under it Codex gets
`-c sandbox_mode="danger-full-access"`, Claude `--settings '{"sandbox":{"enabled":false}}'`, Copilot
`--no-sandbox` and Cursor `--sandbox disabled` (before `acp`, `Rules::seatbelt_before`);
Linux nests, so nothing changes there. The sandbox is outermost: a `Launcher` prefix runs inside
it. Relaunches and handoffs keep it (a handoff resolves the rules again for the new harness).

A host that can't sandbox (no `bwrap`, user namespaces blocked as on Ubuntu's AppArmor default,
`sandbox-exec` missing or refusing) still starts the harness, unconfined: each mechanism is tried
once with `true` first. What was applied goes to the session's `sandbox` file, and both the launch
script and `status_script` print it as a `B` line (`detached::parse_sandbox`).
`Session::on_launched` and `Session::on_status` read it into `Session::sandbox`, and when the
harness runs unconfined they emit an `Event::Notice` once per client, so attaching clients see it
too. `sandbox::probe_script` tells a client (and `acc doctor`) up front what a host can do.
With `LaunchRequest::require_sandbox` (kept in `spec.json`, `Rules::required` in the launch spec)
such a host doesn't start the harness at all: the launch records the refusal as the session's exit
and fails with `detached::EXIT_NO_SANDBOX` (7), its stderr saying why and its stdout still carrying
the `B` line. `require_sandbox` without a `sandbox` is refused (`SessionError::NoSandbox`).

**Usage across sessions.** Harnesses count differently: Claude and the ACP agents report each
turn's tokens, Codex and pi running totals (pi's start over with a new session), and all of them a
running total for cost. `usage::Spending` turns a session's `Usage` events into what was spent, in
quarter-hour buckets (every UTC offset in use is a multiple of 15 minutes), and
`Session::usage_record` hands it out with the newest quota the session reported. `usage::roll_up`
adds records up per account (or plan, when the harness names no account), keeping each quota
window's newest reading, and per local day in the time zone the client gives. Cost in other units
(`Usage::other_cost`, Copilot's AI Credits) is counted the same way into `Spend::other_costs`, one
total per unit, and never added to `cost_usd`. Clients keep records
of removed sessions to count them. The log has no times, so usage replayed on attach is dated to the
session's start; usage read live is dated by the client's clock, and snapshots keep the dates.
Those dates can't order quota readings across sessions, so `roll_up` orders them by the readings
first: a later `resets_at` is a later window, and within one window the higher `used_percent` is
newer. Only readings that tie fall back to the dates.

**Handoff.** `Command::Handoff { harness, prompt }` continues a conversation in another harness
(Claude is out of quota: go on in Codex). The detached session answers with `Outbound::Relaunch`: a
session of the other harness on the same directory and worktree, whose first prompt is
`handoff::primer`, the conversation so far (messages, commands with their output and exit code,
changed files, tools, subagent reports; reasoning left out) followed by `prompt` as the user's next
message, or a request to sum up and wait. The primer keeps the newest entries within
`PRIMER_CHARS` and clips any one entry to its start and end. A prompt works from every harness to
every other; writing a native session file instead (pi's or Claude's JSONL) would depend on
undocumented formats and their versions, so ACC doesn't. Drivers alone refuse the command
(`Unsupported`); the original session keeps running until the client stops it.

**Skills and MCP servers.** `acc-loadout` owns these. It never reads a driver or a live session.
`acc-ffi` and `acc-wasm` re-export it under the same names with the `loadout` feature, which is on
by default. Every harness reads skills from a directory of its own and MCP
servers from a config file of its own, in its own spelling; `acc-loadout` knows those places at user
scope and per project and follows the script-plus-pure-function rule, so one client manages them on
the Mac and on any SSH host alike. Skills live once in a store, `~/.agents/skills/<name>/SKILL.md`
(or `<project>/.agents/skills`, the layout the `skills` CLI uses), and a harness has one when its
skills directory holds a relative symlink to the store entry (`~/.claude/skills`, `~/.codex/skills`,
`~/.cursor/skills`, `~/.copilot/skills`, `~/.config/opencode/skills`) or when it reads the store
itself (pi, Antigravity and Mistral Vibe, which also have `~/.pi/agent/skills`, `~/.gemini/skills` and
`~/.vibe/skills`, and every harness but Claude in a project). `skills::list_script` prints the store (each
skill's front matter and files, the lock file) and every harness's directory, and `parse_listing`
turns that into skills with a `LinkState` per harness (linked, native, missing, or foreign when a
real directory or another symlink is in the way) and the skills living only inside a harness's
directory; `link_script`, `unlink_script`, `adopt_script` (move one into the store, link left
behind), `write_script` and `remove_script` change one thing each and exit `EXIT_CONFLICT` or
`EXIT_NO_SKILL` when they can't. `skills::issues` checks a `SKILL.md`'s front matter the way the
spec does. MCP servers stay in the harnesses' files, read into one `McpServer` shape (stdio, HTTP or
SSE, enabled, plus the harness-specific extras) by `mcp::servers` from `mcp::read_script`'s output,
and edited by `mcp::upsert`, `mcp::remove` and `mcp::set_enabled` in place: `acc_loadout::json` splices
one value of a JSON(C) file and `acc_loadout::toml` one table of Codex's `config.toml`, so comments, key
order and the unrelated state those files carry survive. `mcp::write_script` writes the result back
after a copy to `~/.acc/backups/`. Claude (`~/.claude.json`, `.mcp.json`, `type: stdio/http/sse`),
Codex (`[mcp_servers.<name>]`), Cursor (`mcp.json`, `url`, `disabled`), Copilot
(`mcp-config.json`, `type: local`, `tools`), opencode (`opencode.json(c)`, `mcp`, `command` as an
array, `enabled`), pi (`~/.pi/agent/mcp.json`, `.pi/mcp.json`, `enabled`, no SSE), Antigravity
(`~/.gemini/config/mcp_config.json` only, `serverUrl`, `disabled`, no SSE) and Mistral Vibe
(`~/.vibe/config.toml`, `.vibe/config.toml`, `[[mcp_servers]]`, `disabled`, no SSE); Claude's and
Copilot's files can't keep a disabled server, so `set_enabled` is `Unsupported` there.

**Accounts.** `acc-accounts` owns sign-in, beside the core and in the same script-plus-pure-function
shape as `acc-loadout`; `acc-ffi` and `acc-wasm` re-export it with the `accounts` feature, on by
default. acc never switches accounts by itself: it reports, and relaunches when the client asks.

*Status.* `status::status_script` checks every harness in one offline run, each block guarded by
`command -v` and `timeout 8`, and `status::parse` turns its tab-separated lines into a
`LoginStatus` per harness (state, method, identity, organization, plan, provider, expiry, which
credential variables are set, and whether the answer came from a command or from files). Claude
answers with `claude auth status --json` (older versions: its credential file and the account in
`.claude.json`), Codex with `codex login status` plus the claims of the `id_token` in `auth.json`,
pi with `pi auth check --no-refresh --offline` for its default provider, and Antigravity with
`agy login --status`. Cursor (whose `agent status` asks the network and always exits 0), Copilot
(no status command; the token is in the keyring, so it is `Unknown` unless `config.json` names a
user) and opencode (`opencode auth list` can hang; its `opencode.db` is read with `sqlite3
-readonly`, else the legacy `auth.json`) are read from their files. **No secret leaves the host:**
scripts print named fields only (`sed`/`awk`, no `jq`), match Codex's status text on the host so a
redacted key prefix stays there, and print only the payload segment of Codex's `id_token`. The
shell tests plant canary tokens in fake credential files and assert none reaches stdout.

*Signing in.* `signin::methods` says what each harness offers: a terminal flow
(`signin::terminal_command`, to run in a PTY on the host, with a device-code or paste-the-URL
variant for hosts without a browser), a key on stdin (`signin::api_key_script`: Codex
`login --with-api-key`, Copilot `login --with-token`; the other CLIs store no key that way, so they
are `Unsupported`), or ACP `authenticate` inside a session. The key travels only as the script's
stdin, never in a command line, launch env or `spec.json`. `signin::signout_script` runs the
harness's own logout (Copilot, pi and opencode have none that runs unattended). Clients re-run the
status script to confirm.

*Profiles.* A profile is a config directory per harness and name, `~/.acc/a/<harness>/<name>/`
(`harness::profile_dir`), selected with the harness's own variable (`Harness::config_dir_env`:
`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `CURSOR_CONFIG_DIR`, `COPILOT_HOME`, `PI_CODING_AGENT_DIR`,
`VIBE_HOME`; opencode and Antigravity have none known, so they are `Unsupported`). `profile::create_script`
symlinks every entry of the default home into it except the login files (Claude `.credentials.json`
and `.claude.json`, Codex and pi `auth.json`, Cursor `auth.json` and `cli-config.json`, Copilot
`config.json`), so instructions, settings, skills and native sessions stay shared, which also keeps
`~/.claude` instructions loading under `CLAUDE_CONFIG_DIR` since Claude 2.1.347.
`LaunchRequest::account` puts the variable in the launch env (a `~/` value is expanded on the
host), keeps the name in `spec.json`, and revivals and relaunches carry it. `Command::SwitchAccount`
answers with `Outbound::Relaunch` under the other profile, replacing the session: Claude, Codex and
pi resume their own session (they find it through the shared links; Claude gets
`--allow-account-switch` on that relaunch only), while the ACP agents start a new session primed
with `handoff::primer`, since they keep sessions per config directory. `UsageRecord::profile` lets
`usage::roll_up` tell apart sessions whose harness names no account, and `headroom::headroom`
ranks a harness's profiles by the fullest quota window, for a client to offer.

Not yet verified: macOS (whether Claude, Copilot and Cursor get a Keychain entry per profile),
whether the ACP agents can load a session made under another profile, and opencode's data-directory
variable.

`detached::fan_in_script` follows any number of logs and transcripts on one SSH channel, tagged per
file, with byte offsets so a restarted follower resumes without loss; closing the channel takes all
its processes down. One long-lived channel per host keeps a client inside sshd's per-connection
session limit however many agents run.

## Subagents

A tool call that runs another agent (Claude's `Agent`, Codex's collab tools `spawn_agent` /
`send_input` / `wait_agent` / `close_agent` / `resume_agent`, opencode's `task`, pi's `subagent`) is
`ItemKind::Subagent`. Its typed view, `item::ItemDetail::Subagent`, carries the agent type, the task,
the harness's id for the child conversation, its status and its report. Every item of that child
conversation — messages, tool calls, commands — carries the subagent item's id as `Event::ItemStarted`'s
`parent`, so `Transcript::children(id)` is the run's own conversation and `Transcript::top_level()` is
the main one with every subagent folded away; `Transcript::subagents()` lists the runs themselves.

A subagent launched in the background (`background` in its `ItemDetail::Subagent`) outlives the turn that
started it: `Transcript::settle` leaves it `Running` until it reports back (or the process exits), so a client doesn't show it as finished
early. When its report will start another turn on its own, the session meanwhile is
`RunState::Waiting` rather than `Done`: Claude (`background_tasks_changed`; the report is queued as a
new turn, so it goes back to `Working` when the last one finishes) and pi (pi-subagents' `async: true`
runs, by `details.asyncId`, until their `subagent-notify`). Codex queues a finished child's
`<subagent_notification>` for the parent without starting a turn, so its turn is simply done.
Copilot keeps the ACP `session/prompt` open until the background agent has reported
back and the follow-up is answered, so it stays `Working`. opencode 2.3 returns the `subagent` call at
once with `rawOutput.metadata.status: "running"` and the child's session id: the item stays `Running`
(`background`), the child's updates that follow go under it, and the prompt's turn ends `Waiting`.
Nothing says when the child is done, so the item completes, with the child's last message as its
report, once the agent has been silent for `acp::WOKEN_TURN_QUIET_MS`, like a woken turn (see
**Woken turns**); the turn the report wakes is one of those.

| Harness | How a subagent shows up | Child conversation |
|---|---|---|
| Claude | `Agent`/`Task` tool call; `system/task_started`, `task_progress`, `task_updated`, `task_notification` merge onto it; a background launch's tool result only acknowledges (`isAsync`), the notification finishes it | `~/.claude/projects/<proj>/<session>/subagents/agent-<id>.jsonl`, named by `agent-<id>.meta.json`'s `toolUseId`; `Driver::launch` adds `--forward-subagent-text` so a driven session streams it live too |
| Codex | 0.162: a `subAgentActivity` item (`kind: started`) names the child thread (`agentThreadId`) and the agent (`agentPath`); its immediate completion only updates it, and a later `subAgentActivity` with another `kind` finishes it with the child's last message as the report. Older: `collabAgentToolCall` (`spawnAgent`, ...) and `thread/started` with `source.subAgent.thread_spawn.parent_thread_id`. `wait` and the other collab tools stay `collabAgentToolCall` | the child's own thread: its `item/*` notifications carry its `threadId`, mapped back to the spawning item |
| Cursor, Copilot, opencode, Antigravity (ACP) | a `task`/`subagent`-shaped tool call (name, or `rawInput.subagent_type`/`agent` with a prompt; Antigravity's `invoke_subagent` and `run_workflow`); the report is opencode's `task_id: …`/`<task_result>` (1.x) or `<subagent sessionID="…">` (2.0) wrapper, unwrapped by the item feed. With stable subagent sessions (schema 1.34, which ACC advertises as `clientCapabilities.subagents`), a `subagent_update` announces the child: it claims the oldest unclaimed subagent tool call of its parent session, or gets an item of its own (`subagent:<child>`) that completes when the child goes `idle` and starts again when it runs. Its title, description and `state` merge onto the item under `subagent`; a `session_message` from parent to child is the `prompt`, one back the `report` | stable: the child's updates and requests carry its own session id; its tool call and message items are keyed `<child>/<id>`, since those ids are only unique per session. opencode forwards the child session's updates under the parent's session id, tagged `_meta["opencode/child-session"]` (the fallback). Antigravity 1.5.25 sends no `subagent_update`: `invoke_subagent` returns as soon as the child starts, and the child's tool calls and permission requests come under the parent's session with ids `<child conversation id>:<call id>`; the first claims the oldest subagent call of the turn without a child, running or returned. Other agents report only the final text |
| pi | the pi-subagents extension's `subagent` tool; an `async: true` launch's result only acknowledges (`details.asyncId`), its `subagent-notify` custom message finishes it | none (no child transcript) |

## State

`RunState` uses OSC 7501's vocabulary (idle, working, blocked{permission,question,auth}, done,
error) plus `exited` and `waiting` (a turn ended with a background subagent still running, whose
report will start another turn on its own). Observations are ranked by source (`Native` >
`Osc7501` > `Transcript` > `ScreenMatch` > `Heuristic`); a lower source only overrides a higher one
once it is stale. ACC's drivers report `Native`; the other sources are for states an embedder sees
outside the harness's output and merges with `observe`.

**Auth.** When an ACP agent answers `session/new`, `session/load` or `session/resume` with
"authentication required" (-32000), the session goes to `blocked{auth}` and an
`Event::AuthRequired { message, methods }` follows with the agent's `authMethods` from
`initialize`: id, name, description, and the `_meta["terminal-auth"]` hint (command, args, env,
label) when the agent gives one (Copilot names `copilot login`). A client runs that command in a
terminal on the host if there is one, then sends `Command::Authenticate { method_id }`; once the
agent accepts, the session opens. A failed `authenticate` leaves the session blocked with another
`AuthRequired`. The other drivers return `Unsupported`.

**Quota.** When an ACP agent answers with "quota exceeded" (-32003, still unstable in ACP; opencode
from 2.6.7), the message says "Quota reached" and when to try again: the time in `data.resetsAt`
(absolute, since drivers have no clock), or else the delay in opencode's `data.retryAfterMs`. On
`session/prompt` the turn ends in `Error` and the session stays usable.

**Labels.** `LaunchRequest::labels` are the embedder's notes on a session (where it came from,
say). ACC stores them in `spec.json`, carries them over to relaunches, and never reads them.

## Research

The design decisions come from the project's research notes: core language and harness survey,
daemonless SSH control, state and usage monitoring, and commands and options.
