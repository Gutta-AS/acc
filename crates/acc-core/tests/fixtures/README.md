# Recorded harness sessions

Real stdout captured from the harnesses on 2026-10-10 (2026-10-12 for the subagent recordings, 2026-10-13 for the background-agent one, 2026-10-14 for Cursor and the Codex subagent, 2026-11-02 for the Claude fork, 2026-11-14 for Cursor 2026.11.05, 2026-11-25 for opencode 2.3.2, 2026-12-07 for Antigravity 1.5.25, 2026-12-16 for its MCP call on 1.5.30),
replayed by the driver tests.

| File | Harness | What it covers |
|---|---|---|
| `claude/hi-and-controls.ndjson` | Claude Code 2.1.296 | `initialize`, one streamed turn, `rate_limit_event`, `get_context_usage`, `set_model` |
| `claude/permission-deny.ndjson` | Claude Code 2.1.296 | `can_use_tool` for Bash answered with deny, session-state frames |
| `claude/subagents.ndjson` | Claude Code 2.1.280 | `--forward-subagent-text`: a foreground and a background `Agent` call, `task_started`/`task_progress`/`task_updated`/`task_notification`, the background one's hand-back as a queued `<task-notification>` |
| `claude/fork-subagent-2.1.316.ndjson` | Claude Code 2.1.316 | `-p` forking by default: an `Agent` call with `subagent_type: "fork"` that runs in the background (`background_tasks_changed`, `task_*`), ends the turn, and wakes a second one with its report; `stream_event` lines dropped, `init` lists cut to four entries |
| `claude/tasks-2.1.332.ndjson` | Claude Code 2.1.332 | `claude -p --model haiku --allowedTools=TaskCreate,TaskUpdate,TaskList,TaskGet` (recorded 2026-12-16; without that flag `-p` has no to-do tool): a `ToolSearch` loads the task tools, three `TaskCreate` calls (id in `tool_use_result.task.id`), then `TaskUpdate` to `in_progress` and `completed` for each; `thinking_tokens` lines dropped, `init` lists cut, thinking signatures replaced |
| `claude/background-agent-wakes.ndjson` | Claude Code 2.1.280 | a turn that ends while its background `Agent` call runs, then the second turn its report starts (no `running` state), then `idle`; `stream_event` and `thinking_tokens` lines dropped |
| `codex/handshake.ndjson` | codex-cli 0.162.1 | `initialize`, `thread/start`, `model/list`, profiles, modes, rate limits without auth |
| `codex/turn-network-error.ndjson` | codex-cli 0.162.1 | a turn that can't reach the API (retries) |
| `acp/cursor-2026.10.01.{in,out}.ndjson` | Cursor Agent 2026.10.01 | `acc acp cursor` with its default model: `Run echo acc-live-test`, the shell call approved with `allow-once`, no usage reported |
| `acp/cursor-2026.11.05.{in,out}.ndjson` | Cursor Agent 2026.11.05 | `acc acp cursor`, two turns: `Run echo acc-live-test` (skill reads, the shell call approved with `allow-once`, `session_info_update` title), then a prompt asking for a subagent: a `Task` tool call (`rawInput._toolName: "task"`) plus a `cursor/task` request that ACC answers with `-32601`. Cursor has no rename request; its only rename is the title update |
| `codex/subagent-0.162.1.ndjson` | codex-cli 0.162.1 | `acc run codex`: the parent spawns one subagent (`subAgentActivity` `started`), waits for it (`collabAgentToolCall` `wait`), the child's reply streams on its own thread, `subAgentActivity` `completed`, then the parent's answer |
| `acp/opencode-2.0.14-subagent.{in,out}.ndjson` | opencode 2.0.14 | a `subagent` tool call to `explore`, whose child session streams under the parent's session id tagged `_meta["opencode/child-session"]` |
| `acp/antigravity-1.5.25-autoreview.{in,out}.ndjson` | Antigravity CLI 1.5.25 | `acc run agy` (recorded 2026-12-07) with `:set mode accept-edits`: `initialize` advertises `_meta.antigravity.autoReview`; `Run the shell command 'touch c.txt'` escalates (a pending `tool_call_update` and the `session/request_permission` carry `_meta.antigravity.autoReview` `{"decision":"escalated","mode":"accept-edits","trigger":{"type":"default_fallback"}}`), approved with `allow`. Its two `available_commands_update` lists were cut to three commands and the account tier (`session/new`'s `_meta`) dropped |
| `acp/antigravity-1.5.25.{in,out}.ndjson` | Antigravity CLI 1.5.25 | `acc acp antigravity` with `toolPermission: "strict"` (so every tool call asks; a scratch settings dir without skills, MCP servers or hooks), Gemini 4 Neon: `Run echo acc-live-test`; a two-hunk `edit_file` whose `session/request_permission` carries one diff per hunk; an `ask_question` `elicitation/create` form answered `blue`; `invoke_subagent` (returns at once) whose child's `run_command`, id `<child conversation>:call_…`, asks for a permission under the parent's session; `run_workflow` (after a permission to read its skill); a backgrounded `sleep 120` interrupted inside the still-open prompt (closed `failed`, `cancelled` reply, then the call reported again with its output); `session/fork` and a turn in the fork; the `session/list` after it. agy has no `session/set_title` or rename command, so no rename |
| `acp/antigravity-1.5.25-load.{in,out}.ndjson` | Antigravity CLI 1.5.25 | `acc acp antigravity --resume` on that session from a new process: the history replayed, then the `session/load` reply |
| `acp/antigravity-1.5.30-mcp.{in,out}.ndjson` | Antigravity CLI 1.5.30 | a raw ACP client (acc's own `initialize`) with `toolPermission: "strict"` in a scratch settings dir and one session MCP server, `weather` (a stdio stub with a `get_forecast` tool): `call_mcp_tool` (lazy MCP loading since 1.5.26; input `ServerName`, `ToolName`, `Arguments`; ACP kind `execute`) asks for a permission, answered `allow`, then returns the stub's text. With `_meta.antigravity.eagerMcpServers: ["weather"]` on `session/new` the same call is instead `mcp_weather_get_forecast` (kind `other`, an added `toolSummary` argument); not kept as a fixture |
| `acp/opencode-2.3.2-background.{in,out}.ndjson` | opencode 2.3.2 | `acc run opencode --model opencode/deepseek-v4.1-flash-free` (recorded 2026-11-25): a `background: true` shell and a background `subagent` (its call completes at once with `rawOutput.metadata.status: "running"`, then the child streams), the turn the child's report wakes inside the prompt, then after `end_turn` the turn the finished shell wakes, with a permission request answered `once`. Nothing followed for two minutes: no reply, usage or update ends that turn |

Edits made when recording: home paths and the Claude session id were replaced, very long lists
(tools, commands, skills, models, context grid) were cut down (Cursor's commands and models to its own, without the recording machine's skills), environment-specific bookkeeping
lines were dropped (the Antigravity workflow skill's 11 kB text was cut), and Codex response ids were renumbered to match the
order `CodexDriver::handshake` sends its requests in. The last line of
`acp/opencode-1.18.35.in.ndjson`, the `session/list` ACC sends after a turn to learn opencode's
name for the session, was added by hand when the driver started sending it (2026-10-23).

Codex 0.162 recordings: `skills/list` was cut to two system skills and MCP startup lines were
dropped. The older Codex collab test (`spawnAgent` with
`thread/started`) is still built from the 0.128 app-server TypeScript types and says so in its doc
comment.
