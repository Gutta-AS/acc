// Types for @acc/node. The core's values are its serde shapes, as in acc-wasm's declarations.

export type HarnessId = "claude" | "codex" | "cursor" | "copilot" | "pi" | "opencode" | "antigravity" | "vibe";

export interface HarnessInfo {
  harness: HarnessId;
  id: string;
  program: string;
  /** Every name the harness can be installed as, `program` first (Cursor: `agent`, `cursor-agent`, `grok`). */
  programs: string[];
  display_name: string;
  native_acp: boolean;
}

export interface LaunchSpec {
  program: string;
  args: string[];
  env: [string, string][];
  protocol: "claude_stream_json" | "codex_app_server" | "acp" | "pi_rpc";
  /** Set for a sandboxed session: the paths it may write and may not read. */
  sandbox?: { workspace: boolean; write: string[]; hide: string[]; show?: string[]; seatbelt_args?: string[]; seatbelt_before?: string; required?: boolean } | null;
}

export type RunState =
  | { state: "idle" }
  | { state: "working"; progress: number | null }
  | { state: "blocked"; kind: "permission" | "question" | "auth" }
  | { state: "done" }
  /** The turn ended, but background work (a background subagent) will start another on its own. */
  | { state: "waiting" }
  | { state: "error" }
  | { state: "exited" };

export type StateSource = "heuristic" | "screen_match" | "transcript" | "osc7501" | "native";

export interface SessionState {
  state: RunState;
  message: string | null;
  source: StateSource;
  /** Milliseconds since the Unix epoch. */
  observed_at_ms: number;
}

export type ItemKind =
  | "user_message" | "agent_message" | "reasoning" | "tool_call" | "command_execution" | "file_change"
  | "subagent";

export type ItemStatus = "running" | "completed" | "failed";

export type ToolKind = "shell" | "edit" | "read" | "fetch" | "mcp" | "other";

export interface FileDiff {
  path: string;
  old_path: string | null;
  kind: "add" | "delete" | "update" | "rename";
  hunks: {
    old_start: number;
    old_lines: number;
    new_start: number;
    new_lines: number;
    lines: { tag: "context" | "add" | "remove"; text: string }[];
  }[];
  added: number;
  removed: number;
}

/**
 * What an item is, the same shape on every harness. `tool` is the
 * harness's own name for the tool (`Bash`, `commandExecution`, `execute`).
 */
export type ItemDetail =
  | { type: "text" }
  | {
      type: "tool";
      tool: string;
      kind: ToolKind;
      title: string;
      /** The tool's arguments. */
      input: unknown;
      output: string | null;
      paths?: string[];
      /** The latest status message of a call that is still running. */
      progress?: string;
    }
  | { type: "command"; tool: string; command: string; cwd: string | null; output: string; exit_code: number | null }
  | { type: "file_change"; tool: string; files: FileDiff[] }
  | {
      type: "subagent";
      tool: string;
      agent: string | null;
      description: string;
      prompt: string | null;
      child: string | null;
      status: string | null;
      output: string | null;
      model: string | null;
      /** Runs on after its turn ends, until it reports back. */
      background?: boolean;
    };

export interface Item {
  id: string;
  kind: ItemKind;
  status: ItemStatus;
  text: string;
  detail: ItemDetail;
  /** The harness's own JSON, every frame merged; for debugging only. */
  native: unknown;
  parent: string | null;
  seq: number;
  /** When the harness says the item began, ms since the Unix epoch (absent where it doesn't time items). */
  started_at_ms?: number;
  /** When the harness says the item finished, ms since the Unix epoch. */
  completed_at_ms?: number;
  /** The session log's length once the line that began the item was read. */
  log_offset?: number;
  /** Who decided whether this tool call runs without asking, when anyone says. */
  approval?: Approval;
  /** ACC's refs to the images a user message carried (absent without images). */
  images?: ImageRef[];
}

/** An image a user message carried, without its bytes. */
export interface ImageRef {
  media_type?: string;
  /** Decoded size, when the bytes were inline. */
  bytes?: number;
  /** Lowercase hex SHA-256 of the decoded bytes, when they were inline. */
  sha256?: string;
  /** The file on the host, when the harness took the image by path. */
  path?: string;
}

export interface Usage {
  input_tokens: number | null;
  output_tokens: number | null;
  cache_read_tokens: number | null;
  cache_write_tokens: number | null;
  cost_usd: number | null;
  context_used: number | null;
  context_window: number | null;
  /** A running total in a unit other than US dollars (Copilot's AI Credits), never added to `cost_usd`. */
  other_cost?: { amount: number; currency: string };
}

export interface QuotaWindow {
  id: string;
  used_percent: number | null;
  window_minutes: number | null;
  resets_at: number | null;
  status: string | null;
}

export interface Quota {
  account: string | null;
  plan: string | null;
  windows: QuotaWindow[];
}

export type PlanStatus = "pending" | "in_progress" | "completed";

export interface PlanEntry {
  content: string;
  status: PlanStatus;
  /** Only ACP agents rank their entries. */
  priority?: "high" | "medium" | "low";
  /** The harness's id for the entry, where it has one (Claude's tasks). */
  id?: string;
  /** How the entry reads while in progress ("Running tests"). */
  active?: string;
}

/** The agent's to-do list, whole. */
export interface Plan {
  entries: PlanEntry[];
  /** Why the plan is what it is, when the harness says (Codex). */
  explanation?: string;
  /** The `subagent` item this plan belongs to; absent for the main conversation's. */
  parent?: string;
}

export interface Goal {
  objective: string;
  status: "active" | "paused" | "blocked" | "usage_limited" | "budget_limited" | "complete";
  tokens_used?: number;
  token_budget?: number;
  time_used_s?: number;
}

export interface PlanCounts {
  completed: number;
  in_progress: number;
  total: number;
}

/** Where the agent is in its work, from `progress()`. */
export interface Progress {
  goal: Goal | null;
  /** The main conversation's to-do list. */
  plan: Plan | null;
  /** Each running subagent's to-do list, by its `subagent` item id. */
  subagent_plans: Record<string, Plan>;
  activity: {
    turns: number;
    /** Tool calls, commands, file changes and subagent runs that finished. */
    items_completed: number;
    items_failed: number;
    /** The newest running item of the main conversation, in a line. */
    current: { id: string; kind: ItemKind; label: string } | null;
    /** When the running turn began (ms since the Unix epoch); null between turns. */
    turn_started_ms: number | null;
    /** When the session last did anything (ms since the Unix epoch). */
    last_activity_ms: number | null;
  };
  counts: PlanCounts | null;
  /** How much of the main plan is done, 0–100. */
  percent: number | null;
  /** The main plan's entry in progress, else the first pending one. */
  current_step: PlanEntry | null;
}

export interface PanelAction {
  label: string;
  command: string;
  args: string;
  prompt?: string;
  destructive?: boolean;
}

/** A dialog's content: sections of rows, each with optional actions. */
export interface Panel {
  id: string;
  title: string;
  sections: {
    title?: string;
    rows: { label: string; value?: string; detail?: string; actions?: PanelAction[] }[];
    actions?: PanelAction[];
  }[];
}

export type Hook = { type: "command"; command: string } | { type: "webhook"; url: string };

/** One event a session follower recorded while no client was connected. */
export interface HostEvent {
  /** Seconds since the Unix epoch, by the host's clock. */
  at: number;
  session: string;
  state: "blocked" | "done" | "error" | "exited";
  kind?: "permission" | "question" | "auth";
  detail?: string;
  code?: number | null;
  /** The session log's length at the time. */
  offset: number;
}

/** Who decided whether a tool call runs, and why, as far as anyone says. */
export interface Approval {
  /** `agent`: the harness approved it on its own; `user`: it escalated to a
   * person; `policy`: one of ACC's policy rules answered. */
  approved_by: "agent" | "user" | "policy";
  /** The harness's own name for what made it decide (Antigravity's trigger type, e.g. `default_fallback`). */
  trigger?: string;
  /** The harness's permission mode it decided in (`auto`, `accept-edits`). */
  mode?: string;
}

export interface PermissionOption {
  id: string;
  label: string;
  /** What answering with it does, when the harness says. */
  kind?: "allow_once" | "allow_always" | "reject_once" | "reject_always";
}

/** One way the agent offers to log in; run it with `{ type: "authenticate" }`. */
export interface AuthMethod {
  id: string;
  name: string;
  description?: string;
  /** A login command to run in a terminal on the agent's host first (ACP `_meta["terminal-auth"]`). */
  terminal?: { command: string; args?: string[]; env?: Record<string, string>; label?: string };
}

export interface PolicyRule {
  decision: "allow" | "deny";
  /** The harness's tool name, or "shell" | "edit" | "read" | "fetch" | "mcp". */
  tool?: string | null;
  /** Glob over the files the tool acts on, relative to the session's directory. */
  path?: string | null;
  /** A shell command's start, in whole words. */
  command?: string | null;
  /** Matches only calls the harness marks read-only (Copilot's read-only shell commands). No settings file can say it. */
  read_only?: boolean;
}

export interface Spend {
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  cost_usd: number;
  /** Cost in units other than US dollars (Copilot's AI Credits), by unit; never part of `cost_usd`. */
  other_costs?: Record<string, number>;
}

/** One session's spending, from `AccSession.usageRecord()`. Keep it for sessions that are gone. */
export interface UsageRecord {
  session_id: string;
  harness: HarnessId;
  /** Quarter-hour buckets, oldest first; `start_ms` is ms since the Unix epoch. */
  buckets: { start_ms: number; spend: Spend }[];
  quota?: Quota;
  quota_at_ms?: number;
  /** The account profile the session ran under. */
  profile?: string;
}

export interface UsageRollup {
  total: Spend;
  accounts: {
    harness: HarnessId;
    /** The account profile its sessions ran under; absent for the default login. */
    profile?: string;
    account: string | null;
    plan: string | null;
    sessions: number;
    spend: Spend;
    quota: Quota | null;
  }[];
  /** Oldest first; `date` is `YYYY-MM-DD` in the time zone given. */
  days: { date: string; spend: Spend; harnesses: { harness: HarnessId; spend: Spend }[] }[];
}

export interface PlanEntry {
  content: string;
  status: "pending" | "in_progress" | "completed";
  priority?: "high" | "medium" | "low";
}

/** The agent's to-do list, whole: `entries`, or a Markdown document in `markdown`.
 *  A plan replaces the previous one with the same `id` (absent: the single unnamed plan). */
export interface Plan {
  id?: string;
  entries: PlanEntry[];
  markdown?: string;
  /** Absolute path of the file holding a Markdown plan, if any. */
  path?: string;
  explanation?: string;
}

export type Event =
  | { type: "session_started"; harness: HarnessId; native_id: string; model: string | null }
  | ({ type: "state_changed" } & SessionState)
  | { type: "item_started"; id: string; kind: ItemKind; parent?: string; detail: ItemDetail; started_at_ms?: number; native?: unknown }
  | { type: "item_delta"; id: string; text: string }
  | { type: "item_updated"; id: string; detail: ItemDetail; native?: unknown }
  | { type: "item_completed"; id: string; status: ItemStatus; detail: ItemDetail; completed_at_ms?: number; native?: unknown }
  | {
      type: "permission_requested";
      request_id: string;
      title: string;
      options: PermissionOption[];
      /** A question (any text is an answer) rather than an approval. */
      kind: "permission" | "question" | "auth";
      item_id?: string;
      /** The tool call to approve, typed; absent for questions. */
      detail?: ItemDetail;
      /** The harness's own tool input or request parameters; a question's questions. */
      native?: unknown;
      /** Who the harness says decides it (`user` when its auto review escalated the call). */
      approval?: Approval;
      /** The harness says the call only reads (Copilot's read-only shell commands); absent when not. */
      read_only?: boolean;
    }
  /** Who decided whether a tool item runs without asking; becomes its `approval`. */
  | { type: "item_approval"; id: string; approval: Approval }
  /** The agent needs a login before the session opens (state is blocked on auth). */
  | { type: "auth_required"; message: string; methods: AuthMethod[] }
  | { type: "permission_resolved"; request_id: string }
  | ({ type: "usage" } & Usage)
  | ({ type: "quota" } & Quota)
  | { type: "title_changed"; title: string }
  | { type: "commands_changed" }
  | { type: "options_changed" }
  | { type: "notice"; message: string }
  | ({ type: "panel" } & Panel)
  | ({ type: "plan" } & Plan)
  /** `goal: null` clears it. */
  | { type: "goal"; goal: Goal | null }
  | { type: "plan_removed"; id: string }
  /** The turn's aggregated unified diff so far; a newer one replaces it. */
  | { type: "turn_diff"; turn_id?: string; diff: string }
  | { type: "turn_completed" }
  | { type: "exited"; code: number | null }
  | { type: "unrecognized"; raw: string }
  | { type: "native"; kind: string; payload?: unknown };

export type OptionId = "model" | "effort" | "mode" | "permission";

export type Command =
  /** `synthetic`: relayed, not typed by the user (another session, a script,
   * a fan-in); Claude gets it as `isSynthetic`, other harnesses ignore it. */
  | { type: "prompt"; text: string; attachments?: Attachment[]; synthetic?: boolean }
  | { type: "interrupt" }
  | { type: "compact"; hint?: string | null }
  | { type: "new" }
  | { type: "fork" }
  | { type: "rename"; name: string }
  | { type: "review" }
  | { type: "shell"; command: string }
  | { type: "set_option"; id: OptionId; value: string }
  | { type: "answer_permission"; request_id: string; option_id: string }
  | { type: "invoke"; name: string; args: string }
  /** Log in with one of `auth_required`'s methods (ACP agents only). */
  | { type: "authenticate"; method_id: string }
  | { type: "refresh" }
  | { type: "handoff"; harness: HarnessId; prompt?: string | null }
  /** Continue under another account profile (`null`: the default login); a detached session answers with a relaunch. */
  | { type: "switch_account"; account?: string | null };

/** The agent's to-do list (Codex's turn plan, ACP's plan, Claude's `TodoWrite`). A newer plan replaces the old one. */
export interface Plan {
  entries: { content: string; status: "pending" | "in_progress" | "completed"; priority?: "high" | "medium" | "low" }[];
  /** Why the plan is what it is, when the harness says (Codex). */
  explanation?: string;
}

/** A button: runs `{ type: "invoke", name: command, args }`. With `prompt`, ask for text first and append it to `args` after a space. */
export interface PanelAction {
  label: string;
  command: string;
  args: string;
  prompt?: string;
  destructive?: boolean;
}

/** What a TUI would show in a dialog (MCP servers, status, rules). A newer panel with the same `id` replaces the old one. */
export interface Panel {
  /** The palette entry it answers, e.g. `mcp`. */
  id: string;
  title: string;
  sections: {
    title?: string;
    rows: { label: string; value?: string; detail?: string; actions?: PanelAction[] }[];
    actions?: PanelAction[];
  }[];
}

/** An image sent with a prompt, inline. */
export interface Attachment {
  /** `image/png`, `image/jpeg`, `image/gif` or `image/webp`. */
  media_type: string;
  /** Standard base64 with padding. */
  data: string;
}

/** What a palette entry needs before it is invoked; the answer is `args`. */
export type CommandInput =
  | { kind: "option"; id: OptionId }
  | { kind: "choice"; choices: { value: string; label: string; description?: string }[]; required: boolean };

export interface CommandEntry {
  name: string;
  description: string;
  arg_hint: string | null;
  source: "builtin" | "custom" | "skill" | "mcp" | "plugin" | "acc";
  exec:
    | { exec: "text" }
    | { exec: "rpc"; method: string }
    | { exec: "endpoint"; method: string; path: string }
    | { exec: "skill_item" }
    /** Only the harness's own TUI can run it; open the TUI instead. */
    | { exec: "terminal" };
  input?: CommandInput;
}

export interface OptionDef {
  id: OptionId;
  values: string[];
  /** Display names for `values`, in order, where the harness gives them. */
  labels?: string[];
  current: string | null;
  apply: "live" | "next_turn" | "restart";
}


export type Compat = "tested" | "newer" | "older" | "unknown";

/** A harness found on a host. */
export interface Availability {
  harness: HarnessId;
  path: string;
  version: string | null;
  compat: Compat;
}

export type DetachedStatus =
  | { status: "alive"; pid: number; size: number }
  | { status: "exited"; code: number | null; size: number }
  /** Gone without recording an exit (the host rebooted): `reviveSession` can start it again. */
  | { status: "interrupted"; size: number }
  | { status: "missing" };

/** What a detached session was started with (`~/.acc/s/<id>/spec.json`). */
export interface SessionSpec {
  v: number;
  id: string;
  harness: HarnessId;
  cwd: string;
  launch: LaunchSpec;
  model: string | null;
  permission: string | null;
  agent?: string;
  resume: string | null;
  fork: boolean;
  native_id: string | null;
  title: string | null;
  created_ms: number;
  parent: string | null;
  labels?: Record<string, string>;
  /** The wrapper the harness runs in, kept so relaunches use it too. */
  launcher?: { prefix: string[]; program: string | null; args: string[] } | null;
  worktree?: string;
  /** The sandbox asked for. */
  sandbox?: Sandbox;
  /** A host that couldn't apply `sandbox` refused to start the harness. */
  require_sandbox?: boolean;
  deny_instead_of_prompting?: boolean;
  system_prompt?: string;
  ask_for_plan?: boolean;
  mcp_servers?: SessionMcpServer[];
  /** Spend cap passed as the harness's launch flag: Claude in `usd`, Copilot in `credits`. */
  spend_cap?: { amount: number; unit: "usd" | "credits" };
  /** The working tree is snapshotted at the edges of each turn. */
  checkpoints?: boolean;
  /** The account profile the session runs under. */
  account?: string;
}

/** A detached session on a host. */
export interface DetachedInfo {
  id: string;
  status: DetachedStatus;
  /** The log's last change, in seconds since the Unix epoch. */
  modified: number | null;
  /** `null` for sessions an older ACC started. */
  spec: SessionSpec | null;
}

export interface SessionConfig {
  harness: HarnessId;
  /** Absolute working directory on the host. */
  cwd: string;
  /** The harness's own id of a session to resume. */
  resume?: string | null;
  model?: string | null;
  /** Agent persona to start with (Copilot `--agent`); other harnesses ignore it. */
  agent?: string | null;
  /** Unique among clients sharing one harness process. Defaults to "acc". */
  client_tag?: string | null;
  /** Confine the harness (Seatbelt on macOS, bubblewrap on Linux). `{}` is the opinionated preset. */
  sandbox?: Sandbox | null;
}

/**
 * An MCP server for one session: stdio, or streamable HTTP (Claude, Codex, and ACP agents that
 * advertise `mcpCapabilities.http`; pi fails the launch, other ACP agents fail the session). Claude reads them from `~/.acc/s/<id>/mcp.json` (mode 0600), never from its
 * command line, so headers stay out of the process list.
 */
export type SessionMcpServer =
  | { name: string; command: string; args?: string[]; env?: Record<string, string> }
  | { name: string; url: string; headers?: Record<string, string> };

/** acc-core's LaunchRequest, serde shape (snake_case). */
export interface LaunchRequest {
  harness?: HarnessId;
  /** Working directory on the host; absolute for ACP harnesses. */
  cwd: string;
  model?: string | null;
  /** Claude permission mode, Codex profile or approval policy, Cursor `yolo`, opencode `auto`, Copilot `allow_all`. */
  permission?: string | null;
  /** Agent persona to start with (Copilot `--agent`); other harnesses ignore it. */
  agent?: string | null;
  /** The harness's own id of a session to resume. */
  resume?: string | null;
  /** With `resume`: continue in a new session forked from it. */
  fork?: boolean;
  title?: string | null;
  /** First prompt, sent as soon as the harness can take it. */
  prompt?: string | null;
  /** Images sent with the first prompt. */
  attachments?: Attachment[];
  /** The session this one continues (fork) or replaces (restart), kept in `spec.json`. */
  parent?: string | null;
  /** Stop `parent` once this one runs (a relaunch rather than a new session). */
  replaces_parent?: boolean;
  /** The embedder's notes, kept in `spec.json`. */
  labels?: Record<string, string>;
  /** Start inside a wrapper, from another executable, or with extra flags. */
  launcher?: { prefix?: string[]; program?: string | null; args?: string[] } | null;
  /** The worktree `cwd` is in (`addWorktree`'s `name`). */
  worktree?: string | null;
  sandbox?: Sandbox | null;
  /** With `sandbox`: a host that can't apply it fails the launch `[SandboxUnavailable]` instead of running unconfined. */
  require_sandbox?: boolean;
  /** Claude: deny tool calls that would wait on a permission prompt. */
  deny_instead_of_prompting?: boolean;
  /** Appended to the harness's own system prompt. */
  system_prompt?: string | null;
  /** Ask the agent to keep a to-do list (one sentence after the system prompt); skipped on pi and on ACP agents that can't take a system prompt. */
  ask_for_plan?: boolean;
  mcp_servers?: SessionMcpServer[];
  /** Claude in `usd`, Copilot in `credits`; other harnesses can't take one. */
  spend_cap?: { amount: number; unit: "usd" | "credits" } | null;
  /** Snapshot the working tree at the edges of each turn. */
  checkpoints?: boolean;
}

/** What a sandboxed session may do. */
export interface Sandbox {
  /** `workspace` (default): the working directory and its repository are writable. */
  preset?: "workspace" | "read_only";
  /** Extra writable paths, absolute or `~/...`. */
  write?: string[];
  /** Extra unreadable paths. */
  hide?: string[];
  /** Leave `~/.ssh`, `~/.aws` and the other credentials readable. */
  show_credentials?: boolean;
}

/** What the host's sandbox did when the session started. */
export type SandboxApplied =
  | { type: "seatbelt" }
  | { type: "bwrap" }
  | { type: "none"; reason: string };

/** Exactly one of `password`, `privateKey` or `agent`. */
export interface SshAuth {
  password?: string;
  /** OpenSSH, PEM or PuTTY format. */
  privateKey?: string;
  passphrase?: string;
  /** Use an SSH agent, at `agentSocket` or `$SSH_AUTH_SOCK`. */
  agent?: boolean;
  agentSocket?: string;
}

/** Exactly one of `fingerprints`, `knownHosts` or `acceptAny`. */
export interface HostKeyCheck {
  /** `SHA256:…`, as `ssh-keygen -lf` prints them. */
  fingerprints?: string[];
  knownHosts?: string;
  /** Trust on first use: connect, read `hostKeyFingerprint()`, pin it. */
  acceptAny?: boolean;
}

export interface SshConfig {
  host: string;
  /** Default 22. */
  port?: number;
  user: string;
  auth: SshAuth;
  hostKey: HostKeyCheck;
  connectTimeoutMs?: number;
  keepaliveIntervalMs?: number;
  keepaliveMax?: number;
  /**
   * Dial through a SOCKS5 proxy (`host:port`, such as tailscaled's `--socks5-server`). `remoteDns`
   * (default true) lets the proxy resolve `host`, as MagicDNS names need.
   */
  proxy?: { socks5: string; remoteDns?: boolean };
}

export interface ExecOutput {
  stdout: Buffer;
  stderr: Buffer;
  /** `null` when the script was killed by a signal. */
  exitCode: number | null;
}

/** Thrown errors carry acc-ffi's `AccError` variant name as `code`. */
export type AccErrorCode =
  | "Timeout" | "Disconnected" | "AuthRejected" | "HostKeyRejected" | "Agent" | "NotRunning"
  | "Remote" | "Driver" | "InvalidArgument" | "Ssh" | "Local" | "Internal" | "NotResumable"
  /** `launch` with `require_sandbox`, on a host that can't sandbox: the harness never started. */
  | "SandboxUnavailable";

/** A host reachable over SSH. Connects on first use and redials whenever the connection dropped. */
export declare class SshHost {
  constructor(config: SshConfig);
  /**
   * This machine, as the user this process runs as: its sessions, from any client, without a
   * login. Scripts run with `sh` and a login's environment, not this process's.
   */
  static local(): SshHost;
  isLocal(): boolean;
  /** Connects now, to surface login and host-key errors early. */
  connect(): Promise<void>;
  reconnect(): Promise<void>;
  /** Closes the connection. Detached sessions keep running. */
  disconnect(): Promise<void>;
  /** SHA-256 fingerprint of the key the host presented on the last dial. */
  hostKeyFingerprint(): string | null;
  exec(script: string, stdin?: Buffer | null): Promise<ExecOutput>;
  /** The harnesses installed on the host. */
  probe(): Promise<Availability[]>;
  /** The detached sessions on the host, from any client. */
  listSessions(): Promise<DetachedInfo[]>;
  /** Starts a harness detached as session `id` (`[A-Za-z0-9_-]{1,64}`). */
  launchSession(id: string, config: SessionConfig): Promise<RemoteSession>;
  /**
   * Starts session `id` from a full launch request: permission, launcher, worktree, sandbox and
   * `require_sandbox`, system prompt, MCP servers, spend cap, labels and the first prompt are all
   * honoured and kept in `spec.json`. `clientTag` defaults to "acc". Fails `[SandboxUnavailable]`
   * when `require_sandbox` is set and the host can't sandbox, `[InvalidArgument]` for a request the
   * core refuses and `[Driver]` for what the harness can't take (an HTTP MCP server on pi, say).
   */
  launch(id: string, request: LaunchRequest, clientTag?: string | null): Promise<RemoteSession>;
  /**
   * Makes (or reuses) git worktree `name` (`[A-Za-z0-9_-]{1,64}`, under `~/.acc/w/`) for the
   * repository `cwd` is in: from `base` (default: the remote's default branch, fetched first with
   * `fetch`; `HEAD` without a remote) on `branch` (default `acc/<name>`). `path` is the directory
   * matching `cwd` in it; launch there with `worktree: name`.
   */
  addWorktree(
    cwd: string,
    name: string,
    options?: { base?: string | null; branch?: string | null; fetch?: boolean },
  ): Promise<{ path: string; branch: string }>;
  /** What a sandboxed session would get on the host now, without starting a harness. */
  probeSandbox(): Promise<SandboxApplied>;
  /** Joins a running session, replaying its log, then follows it live. */
  attachSession(id: string, config: SessionConfig): RemoteSession;
  /**
   * Starts a session again after it stopped running (the host rebooted, or it exited),
   * resuming the harness's own session. Fails `[NotResumable]` when the harness never
   * reported a session id, and while it still runs.
   */
  reviveSession(id: string, clientTag: string): Promise<RemoteSession>;
  /** Deletes an exited session's files. */
  removeSession(id: string): Promise<void>;
  /**
   * Runs a declarative `Workflow` (built in TS/JS with `flow.*` or parsed from YAML/JSON)
   * on this host (local or SSH) and returns the portable `FlowRunReport`.
   * Optional `onEvent` receives real-time `RunnerEvent`s (including mid-step session updates).
   */
  runFlow(
    runId: string,
    workflow: Workflow,
    options: RunFlowOptions,
    onEvent?: ((event: RunnerEvent) => void) | null,
  ): Promise<FlowRunReport>;
}

/** A harness running detached on a host: commands in, events out. */
export declare class RemoteSession {
  readonly id: string;
  readonly harness: HarnessId;
  /** Log bytes delivered so far. */
  readonly offset: number;
  /**
   * Waits for the next events, reconnecting as needed; after the exit, `[exited]` on every call.
   * Keep one caller waiting on it: an abandoned call can drop the events it was about to return.
   */
  nextEvents(): Promise<Event[]>;
  /** Delivered whole and at most once. */
  send(command: Command): Promise<void>;
  /** Asks the harness to exit; `nextEvents` then reports it. */
  stop(): Promise<void>;
  status(): Promise<DetachedStatus>;
  /** What the host's sandbox applied; when it couldn't, the first `nextEvents` brings a notice. */
  sandbox(): SandboxApplied | null;
  state(): SessionState | null;
  observe(state: SessionState): boolean;
  nativeId(): string | null;
  commands(): CommandEntry[];
  options(): OptionDef[];
  items(): Item[];
  /** Items that didn't run inside a subagent. */
  topLevelItems(): Item[];
  /** Where the agent is in its work: its plans, goal and activity. */
  progress(): Progress;
}

// ---------------------------------------------------------------------------
// Composable multi-agent workflows (acc-flow)

export type OutputFormat = "text" | "json";
export type MergeStrategy = "merge" | "squash";
export type ConflictPolicy = "fail" | "skip";
export type FlowStatus = "running" | "waiting_for_gate" | "completed" | "failed";

export interface InputSpec {
  description?: string;
  required?: boolean;
  default?: unknown;
}

export interface AgentDefaults {
  permission?: string;
  sandbox?: LaunchRequest["sandbox"];
  require_sandbox?: boolean;
  policy?: Policy;
  spend_cap?: SpendCap;
  timeout_secs?: number;
  worktree_base?: string;
  worktree_fetch?: boolean;
  account?: string;
  launcher?: LaunchRequest["launcher"];
}

export interface AgentNode {
  kind: "agent";
  id: string;
  harness: HarnessId;
  model?: string;
  prompt: string;
  attachments?: Attachment[];
  system_prompt?: string;
  permission?: string;
  agent?: string;
  account?: string;
  launcher?: LaunchRequest["launcher"];
  sandbox?: LaunchRequest["sandbox"];
  require_sandbox?: boolean;
  policy?: Policy;
  spend_cap?: SpendCap;
  ask_for_plan?: boolean;
  output?: OutputFormat;
  timeout_secs?: number;
  labels?: Record<string, string>;
}

export interface ShellNode {
  kind: "shell";
  id: string;
  command: string;
  env?: Record<string, string>;
  output?: OutputFormat;
  timeout_secs?: number;
  allow_failure?: boolean;
}

export interface WorktreeNode {
  kind: "worktree";
  id: string;
  name?: string;
  base?: string;
  branch?: string;
  fetch?: boolean;
  body: FlowNode;
}

export interface RetryNode {
  kind: "retry";
  id: string;
  max_retries: number;
  body: FlowNode;
}

export interface MergeNode {
  kind: "merge";
  id: string;
  strategy?: MergeStrategy;
  on_conflict?: ConflictPolicy;
  body: FlowNode;
}

export interface SequenceNode {
  kind: "sequence";
  id: string;
  steps: FlowNode[];
}

export interface ParallelNode {
  kind: "parallel";
  id: string;
  branches: FlowNode[];
  max_concurrency?: number;
  fail_fast?: boolean;
}

export interface MapNode {
  kind: "map";
  id: string;
  items_from: string;
  item_var?: string;
  max_concurrency?: number;
  fail_fast?: boolean;
  body: FlowNode;
}

export interface GateNode {
  kind: "gate";
  id: string;
  prompt: string;
}

export type FlowNode =
  | AgentNode
  | ShellNode
  | WorktreeNode
  | RetryNode
  | MergeNode
  | SequenceNode
  | ParallelNode
  | MapNode
  | GateNode;

export interface Workflow {
  schema_version?: number;
  name: string;
  description?: string;
  defaults?: AgentDefaults;
  inputs?: Record<string, InputSpec>;
  root: FlowNode;
}

export interface NodeOutput {
  text: string;
  json?: unknown;
  worktree?: { name: string; branch: string; cwd?: string };
  worktrees?: { name: string; branch: string; cwd?: string }[];
  diff?: { files: number; added: number; removed: number; path?: string };
  exit_code?: number;
  timed_out?: boolean;
  duration_ms?: number;
  stdout_path?: string;
  stderr_path?: string;
  session_id?: string;
  resolved_model?: string;
  turns?: number;
  usage?: Usage;
}

export interface NodeTrace {
  instance_id: string;
  parent_instance_id?: string;
  logical_id: string;
  kind: string;
  status:
    | { state: "pending" }
    | { state: "running" }
    | { state: "waiting_gate" }
    | { state: "merging" }
    | { state: "completed" }
    | { state: "failed"; error: string }
    | { state: "skipped" };
  failure_kind?: "error" | "timed_out" | "auth_required";
  attempts: number;
  started_at_ms?: number;
  finished_at_ms?: number;
  output?: NodeOutput;
}

export type FlowAction =
  | { action: "prepare_worktree"; task_id: string; instance_id: string; step_id: string; name: string; base: string | null; branch: string | null; fetch: boolean }
  | { action: "capture_diff"; task_id: string; instance_id: string; step_id: string; worktree: { name: string; branch: string; cwd?: string } }
  | { action: "run_agent"; task_id: string; instance_id: string; step_id: string; harness: HarnessId; model: string | null; prompt: string; labels: Record<string, string>; [key: string]: unknown }
  | { action: "run_shell"; task_id: string; instance_id: string; step_id: string; command: string; env?: Record<string, string>; output: OutputFormat; timeout_secs: number | null; allow_failure: boolean; worktree: { name: string; branch: string; cwd?: string } | null }
  | { action: "merge_worktrees"; task_id: string; instance_id: string; step_id: string; worktrees: { name: string; branch: string; cwd?: string }[]; strategy: MergeStrategy; on_conflict: ConflictPolicy }
  | { action: "await_gate"; task_id: string; instance_id: string; step_id: string; prompt: string };

export interface TaskResult {
  task_id: string;
  outcome:
    | { outcome: "worktree_prepared"; worktree: { name: string; branch: string; cwd?: string } }
    | { outcome: "worktree_failed"; error: string }
    | { outcome: "diff_captured"; diff?: { files: number; added: number; removed: number; path?: string } }
    | { outcome: "agent_completed"; text: string; session_id?: string; resolved_model?: string; turns?: number; duration_ms?: number; usage?: Usage }
    | { outcome: "agent_failed"; error: string; kind?: "error" | "timed_out" | "auth_required"; session_id?: string; resolved_model?: string; turns?: number; duration_ms?: number; usage?: Usage }
    | { outcome: "shell_completed"; stdout: string; stderr: string; exit_code: number | null; timed_out?: boolean; duration_ms?: number; stdout_path?: string; stderr_path?: string }
    | { outcome: "merge_completed"; merged: string[]; skipped: string[]; error?: string }
    | { outcome: "gate_resolved"; approved: boolean; feedback?: string };
}

export interface FlowSnapshot {
  version: number;
  run_id: string;
  workflow: Workflow;
  inputs: Record<string, unknown>;
  trace_context?: Record<string, string>;
  next_task_seq: number;
  root: unknown;
}

export type RunnerEvent =
  | { event: "flow_started"; run_id: string; workflow_name: string; at_ms: number; trace_context?: Record<string, string> }
  | { event: "action_dispatched"; task_id: string; instance_id: string; step_id: string; kind: string; detail: string; at_ms: number }
  | { event: "step_session_update"; task_id: string; instance_id: string; step_id: string; session_id: string; at_ms: number; session_event: Event }
  | { event: "task_finished"; task_id: string; instance_id: string; step_id: string; ok: boolean; failure_kind?: string; error?: string; at_ms: number; wall_ms: number; outcome?: TaskResult["outcome"] }
  | { event: "merge_worktree"; instance_id: string; worktree: string; branch: string; merged: boolean; at_ms: number; error?: string }
  | { event: "flow_finished"; run_id: string; status: FlowStatus; error?: string; at_ms: number; wall_ms: number };

export interface GateDecision {
  approved: boolean;
  feedback?: string;
}

export interface RunFlowOptions {
  cwd: string;
  inputs?: Record<string, unknown>;
  traceContext?: Record<string, string>;
  outDir?: string;
  writeReport?: boolean;
  recordWire?: boolean;
  keepSessions?: boolean;
  defaultTimeoutSecs?: number;
  autoApproveGates?: boolean;
  /** Per-`instance_id` or per-`step_id` decisions when `autoApproveGates` is false. */
  gateDecisions?: Record<string, GateDecision>;
  emitStepEvents?: boolean;
  emitStepDeltas?: boolean;
}

export interface FlowRunReport {
  run_id: string;
  workflow_name: string;
  cwd: string;
  status: FlowStatus;
  error?: string;
  started_at_ms: number;
  finished_at_ms: number;
  wall_ms: number;
  trace_context?: Record<string, string>;
  total_cost_usd: number;
  total_input_tokens: number;
  total_output_tokens: number;
  output?: NodeOutput;
  traces: NodeTrace[];
  snapshot: FlowSnapshot;
}

/** Sans-IO composable workflow state machine. */
export declare class FlowEngine {
  constructor(
    runId: string,
    workflow: Workflow,
    inputs?: Record<string, unknown> | null,
    traceContext?: Record<string, string> | null,
  );
  static restore(snapshot: FlowSnapshot): FlowEngine;
  readonly runId: string;
  status(): FlowStatus;
  isFinished(): boolean;
  output(): NodeOutput | null;
  error(): string | null;
  traces(): NodeTrace[];
  traceContext(): Record<string, string>;
  snapshot(): FlowSnapshot;
  poll(nowMs?: number | null): FlowAction[];
  complete(result: TaskResult, nowMs?: number | null): void;
}

/** Typed code-first workflow builder helpers producing canonical `Workflow` / `FlowNode` IR. */
export declare const flow: {
  workflow(name: string, options: Omit<Workflow, "schema_version" | "name">): Workflow;
  agent(id: string, harness: HarnessId, options: Omit<AgentNode, "kind" | "id" | "harness">): AgentNode;
  shell(id: string, command: string, options?: Omit<ShellNode, "kind" | "id" | "command">): ShellNode;
  worktree(id: string, body: FlowNode, options?: Omit<WorktreeNode, "kind" | "id" | "body">): WorktreeNode;
  retry(id: string, maxRetries: number, body: FlowNode): RetryNode;
  merge(id: string, body: FlowNode, options?: Omit<MergeNode, "kind" | "id" | "body">): MergeNode;
  sequence(id: string, steps: FlowNode[]): SequenceNode;
  parallel(id: string, branches: FlowNode[], options?: Omit<ParallelNode, "kind" | "id" | "branches">): ParallelNode;
  map(id: string, itemsFrom: string, body: FlowNode, options?: Omit<MapNode, "kind" | "id" | "items_from" | "body">): MapNode;
  gate(id: string, prompt: string): GateNode;
  parse(spec: string): Workflow;
  validate(workflow: Workflow): void;
  toYaml(workflow: Workflow): string;
};

export declare function parseWorkflow(spec: string): Workflow;
export declare function validateWorkflow(workflow: Workflow): void;
export declare function workflowToYaml(workflow: Workflow): string;

// ---------------------------------------------------------------------------
// Local-first reactive sync store (acc-sync)

export interface SyncState {
  hosts?: Record<string, unknown>;
  sessions?: Record<string, unknown>;
  flows?: Record<string, unknown>;
  ops?: Record<string, unknown>;
}

export interface SyncSnapshot {
  version: number;
  seq: number;
  state: SyncState;
}

export type SyncPatch = { op: string; [key: string]: unknown };
export type SyncMutation = { kind: string; [key: string]: unknown };
export type SyncClientMsg =
  | { type: "subscribe"; cursor: number; filter?: { host_ids?: string[]; session_ids?: string[]; include_items?: boolean } }
  | { type: "dispatch"; op_id: string; mutation: SyncMutation }
  | { type: "ping"; ts_ms: number };
export type SyncServerMsg =
  | { type: "snapshot"; seq: number; state: SyncState }
  | { type: "delta"; seq: number; patches: SyncPatch[] }
  | { type: "up_to_date"; seq: number }
  | { type: "ack"; op_id: string; seq: number; state: unknown }
  | { type: "pong"; ts_ms: number }
  | { type: "error"; message: string };
export type AttentionItem = { kind: "permission" | "gate"; host_id: string; [key: string]: unknown };

/** Local-first reactive sync store (same surface as acc-ffi and acc-wasm). */
export declare class AccSyncStore {
  constructor();
  static restore(snapshot: SyncSnapshot): AccSyncStore;
  seq(): number;
  state(): SyncState;
  snapshot(): SyncSnapshot;
  attention(): AttentionItem[];
  sessionOffsets(hostId: string): Record<string, number>;
  applyPatches(patches: SyncPatch[]): number;
  applyServerMsg(msg: SyncServerMsg): number;
  enqueueMutation(opId: string, mutation: SyncMutation, nowMs: number): SyncClientMsg;
  handleClientMsg(msg: SyncClientMsg, nowMs: number): SyncServerMsg[];
}

/** An ed25519 key: `privateKey` for `auth.privateKey`, `publicKey` for `authorized_keys`. */
export declare function generateKey(comment: string): { privateKey: string; publicKey: string };
/** A session id for `harness` (`claude-…`) from at least 15 random bytes. */
export declare function newSessionId(harness: HarnessId, entropy: Buffer): string;
export declare function harnesses(): HarnessInfo[];
