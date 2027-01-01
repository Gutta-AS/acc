//! Daemonless, disconnect-proof sessions.
//!
//! The harness runs detached on the host with its stdin on a FIFO and its
//! stdout appended to a log. A client (desktop, or a phone over SSH) attaches
//! by tailing the log from a byte offset and writing to the FIFO. Only POSIX
//! tools (`sh`, `mkdir`, `mkfifo`, `nohup`, `tail`, `cat`, `wc`, `grep`) are
//! used, so nothing is installed on the host. See
//! `research/daemonless-ssh-control.md` §2 and §4.
//!
//! Layout under `$HOME/.acc/s/<session>/`:
//! `in` (FIFO), `out.ndjson`, `err` (and `errp`, a FIFO feeding it, for
//! harnesses whose stderr also goes to the log), `pid`, `boot` (the host's boot id when
//! `pid` was written, so a PID from before a reboot is never mistaken for a
//! live harness; a harness still reading `in` is live whatever it says),
//! `exit`, `spec.json` (one line, a
//! [`crate::session::SessionSpec`]), `sent` (ids of writes already
//! delivered), `lock` (held while writing), and `events.ndjson`,
//! `watch.pid` and `watch.tail` while a [`crate::watch`] follower runs.
//!
//! These functions only build scripts and parse their output; running them
//! (locally, or over an SSH exec channel with [`crate::shell::ssh_command`])
//! is up to the transport.

use crate::exec::Exec;
use crate::harness::{LaunchSpec, Protocol};
use crate::shell::{LOGIN_PATH, SESSION_FILES, join_args, quote};

/// Whether the harness refuses to start when stdout is a regular file
/// (`vibe-acp` checks `S_ISFIFO`/`S_ISSOCK`/`S_ISCHR` on stdin and stdout).
fn needs_stdout_pipe(spec: &LaunchSpec) -> bool {
    spec.protocol == Protocol::Acp
        && std::iter::once(spec.program.as_str())
            .chain(spec.args.iter().map(String::as_str))
            .any(|a| a.rsplit('/').next() == Some("vibe-acp"))
}

/// Root directory for detached sessions, relative to `$HOME`.
pub const ROOT: &str = ".acc/s";

/// pi extension that gives a session its MCP servers: pi (0.99 and later)
/// reads no per-launch MCP config, but an extension can register servers
/// for the running session only. A launch whose arguments name this path
/// (`-e`, pi expands the `~/`) gets the file written by
/// [`SessionDir::launch_script_with_spec`], and the servers in
/// [`PI_MCP_ENV`].
pub const PI_MCP_EXTENSION: &str = "~/.acc/pi/session-mcp.ts";

/// Environment variable holding the session's servers for
/// [`PI_MCP_EXTENSION`]: a JSON object of `mcp.json` `mcpServers` entries.
pub const PI_MCP_ENV: &str = "ACC_MCP_SERVERS";

/// The source of [`PI_MCP_EXTENSION`]. Servers are `direct`, so their
/// tools are declared to the model like built-in ones. On a pi without
/// MCP the extension fails to load, which pi reports.
pub const PI_MCP_EXTENSION_SOURCE: &str = r#"// Written by ACC: registers this session's MCP servers ($ACC_MCP_SERVERS).
export default function (pi) {
  const raw = process.env.ACC_MCP_SERVERS;
  if (!raw) return;
  if (typeof pi.registerMcpServer !== "function") {
    throw new Error("this pi has no MCP support; session MCP servers need pi 0.99 or later");
  }
  for (const [name, config] of Object.entries(JSON.parse(raw))) {
    pi.registerMcpServer(name, { exposure: "direct", ...config });
  }
}
"#;

/// Exit code of [`SessionDir::attach_script`], [`SessionDir::input_script`],
/// [`SessionDir::write_script`] and [`SessionDir::stop_script`] when the
/// session has no running harness.
pub const EXIT_NOT_RUNNING: u32 = 3;

/// Exit code of [`SessionDir::write_script`] when fewer bytes arrived than
/// announced (the connection dropped mid-upload). Nothing was written.
pub const EXIT_INCOMPLETE: u32 = 4;
/// Launch exit status when the harness could not start in its working
/// directory (it does not exist, or is not enterable).
pub const EXIT_NO_CWD: u32 = 5;
/// Launch exit status when the session's harness is already running.
pub const EXIT_RUNNING: u32 = 6;
/// Launch exit status when the sandbox is required
/// ([`crate::sandbox::Rules::required`]) but the host couldn't apply it.
/// The harness never started; stderr says why, and stdout still has the
/// `B` line ([`parse_sandbox`]).
pub const EXIT_NO_SANDBOX: u32 = 7;
/// How many 20 ms ticks the launch script waits for the harness PID before
/// giving up, so a wrapper that dies without a trace cannot hang the launch.
pub const LAUNCH_WAIT_TICKS: u32 = 500;

/// A detached session's directory on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDir {
    id: String,
}

impl SessionDir {
    /// `id` must be ACC-generated: `[A-Za-z0-9_-]{1,64}`.
    pub fn new(id: &str) -> Option<Self> {
        let ok = (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        ok.then(|| Self { id: id.to_owned() })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Where the launch writes Claude's MCP config for the session
    /// ([`SessionDir::launch_exec`]), as a harness argument names it
    /// (`~/.acc/s/<id>/mcp.json`; see [`crate::shell::quote_arg`]).
    pub fn mcp_config_path(&self) -> String {
        format!("{SESSION_FILES}{}/mcp.json", self.id)
    }

    /// Shell expression for the directory (expands `$HOME` on the host).
    fn dir(&self) -> String {
        format!("\"$HOME\"/{ROOT}/{}", self.id)
    }

    /// Script that creates the session and starts the harness detached.
    ///
    /// The harness is found on the `PATH` of the user's login shell. The FIFO
    /// is opened read-write (`<>`) so the harness never sees EOF when a client
    /// disconnects, and `nohup` keeps it alive after SSH hangs up. Prints the
    /// harness PID on success, then an `L` line with the log's length before
    /// this run ([`parse_log_start`]), then for a sandboxed spec a `B` line
    /// ([`parse_sandbox`]). Relaunching an existing id (to resume) keeps
    /// appending to the same log, so client offsets stay valid; it fails
    /// with [`EXIT_RUNNING`] while the harness still runs.
    pub fn launch_script(&self, spec: &LaunchSpec, cwd: &str) -> String {
        self.launch_script_with_spec(spec, cwd, None)
    }

    /// [`SessionDir::launch_script`] that also records `spec_json` (one
    /// line, a [`crate::session::SessionSpec`]) as `spec.json`, so other
    /// clients can list and attach.
    pub fn launch_script_with_spec(&self, spec: &LaunchSpec, cwd: &str, spec_json: Option<&str>) -> String {
        let write_spec = spec_json
            .map(|j| format!("printf '%s\\n' {} >\"$d/spec.json\"\n", quote(j.trim())))
            .unwrap_or_default();
        self.launch_script_writing(spec, cwd, &write_spec)
    }

    /// [`SessionDir::launch_script_with_spec`] as an [`Exec`], which with
    /// `mcp_config` also writes it to [`SessionDir::mcp_config_path`] (mode
    /// 0600). Then `spec_json` and `mcp_config` travel on the script's stdin,
    /// so the secrets they may hold (MCP headers and env values) never
    /// appear on a command line on the host.
    pub fn launch_exec(
        &self,
        spec: &LaunchSpec,
        cwd: &str,
        spec_json: Option<&str>,
        mcp_config: Option<&str>,
    ) -> Exec {
        if spec_json.is_none() && mcp_config.is_none() {
            return Exec::new(self.launch_script(spec, cwd));
        }
        // First line the spec (or an empty one), then the config to the end.
        let mut write = String::from("IFS= read -r acc_spec || acc_spec=\n");
        if spec_json.is_some() {
            write.push_str("printf '%s\\n' \"$acc_spec\" >\"$d/spec.json\"\n");
        }
        let mut stdin = spec_json.map(|j| j.trim().replace('\n', " ")).unwrap_or_default();
        stdin.push('\n');
        if let Some(mcp) = mcp_config {
            write.push_str(
                "(umask 077 && cat >\"$d/mcp.json.$$\") && mv -f \"$d/mcp.json.$$\" \"$d/mcp.json\"\n",
            );
            stdin.push_str(mcp);
        }
        Exec::with_stdin(self.launch_script_writing(spec, cwd, &write), stdin)
    }

    /// The launch script, with `write_spec` (run in the session directory
    /// `$d` before the harness starts) recording the session's files.
    fn launch_script_writing(&self, spec: &LaunchSpec, cwd: &str, write_spec: &str) -> String {
        let env = spec
            .env
            .iter()
            // A leading `~/` is expanded on the host (account profile dirs).
            .map(|(k, v)| format!("{k}={}", quote_path(v)))
            .collect::<Vec<_>>()
            .join(" ");
        let cmd =
            join_args(std::iter::once(spec.program.as_str()).chain(spec.args.iter().map(String::as_str)));
        let env = if env.is_empty() {
            String::new()
        } else {
            format!("env {env} ")
        };
        // The wrapper starts the harness, records its PID, waits for it and
        // records the exit code. `$0` is the session directory. A `cd` that
        // fails is recorded as an exit too, so the launcher below sees it
        // instead of waiting for a PID that never comes.
        // Sandboxed, the command line is built in `"$@"` on the host, which
        // also records what it applied (see `crate::sandbox`).
        // A required sandbox that wasn't applied records the refusal as the
        // exit, which the launcher below reports as `EXIT_NO_SANDBOX`.
        let (setup, run) = match &spec.sandbox {
            Some(rules) => (
                format!(
                    "{}printf '%s\\n' \"$acc_sb\" >\"$0/sandbox\"; {}",
                    crate::sandbox::argv_script(rules, spec),
                    if rules.required {
                        format!(
                            "case $acc_sb in none*) echo {EXIT_NO_SANDBOX} >\"$0/exit\"; exit 1 ;; esac; "
                        )
                    } else {
                        String::new()
                    },
                ),
                "\"$@\"".to_owned(),
            ),
            None => (String::new(), format!("{env}{cmd}")),
        };
        // When the driver reads stderr too, `tee` copies it from a FIFO to
        // both `err` and the log; both append, so whole lines don't mix.
        let (tee, stderr) = if spec.protocol.stderr_in_log() {
            (
                "rm -f \"$0/errp\"; mkfifo \"$0/errp\"; \
                 tee -a \"$0/err\" <\"$0/errp\" >>\"$0/out.ndjson\" & ",
                "2>\"$0/errp\"",
            )
        } else {
            ("", "2>>\"$0/err\"")
        };
        // `vibe-acp` refuses to start when stdout is a regular file
        // (`fstat` requires a FIFO, socket or tty), and on macOS CPython's
        // `asyncio._UnixWritePipeTransport` registers `EVFILT_READ` on a
        // named FIFO which fires as EOF once 16 KiB sit buffered. An
        // anonymous `pipe(2)` avoids both; `exit.tmp` is moved into place
        // only after `cat` has flushed every trailing byte to `out.ndjson`.
        // Also auto-select Vibe's file token store (`VIBE_TOKEN_STORE=file`)
        // when `oidc_tokens.json` exists in `VIBE_HOME` and the caller didn't
        // pin a store, so sandboxed/SSH sessions don't need macOS Keychain
        // write access to refresh rotating OIDC tokens.
        let wrapper = if needs_stdout_pipe(spec) {
            let vibe_home = spec
                .env
                .iter()
                .find(|(k, _)| k == "VIBE_HOME")
                .map(|(_, v)| quote_path(v))
                .unwrap_or_else(|| "\"${VIBE_HOME:-$HOME/.vibe}\"".to_owned());
            let vibe_store = format!(
                "[ -z \"${{VIBE_TOKEN_STORE:-}}\" ] && [ -f {vibe_home}/oidc_tokens.json ] && export VIBE_TOKEN_STORE=file; "
            );
            format!(
                "cd {cwd} 2>>\"$0/err\" || {{ echo {EXIT_NO_CWD} >\"$0/exit\"; exit 1; }}; \
                 {vibe_store}{tee}{setup}( {run} <>\"$0/in\" {stderr} & \
                 echo $! >\"$0/pid\"; wait $!; echo $? >\"$0/exit.tmp\" ) \
                 | cat >>\"$0/out.ndjson\"; mv -f \"$0/exit.tmp\" \"$0/exit\"",
                cwd = quote_path(cwd),
            )
        } else {
            format!(
                "cd {cwd} 2>>\"$0/err\" || {{ echo {EXIT_NO_CWD} >\"$0/exit\"; exit 1; }}; \
                 {tee}{setup}{run} <>\"$0/in\" >>\"$0/out.ndjson\" {stderr} & \
                 echo $! >\"$0/pid\"; wait $!; echo $? >\"$0/exit\"",
                cwd = quote_path(cwd),
            )
        };
        let d = self.dir();
        // Shared by every session, so written whole and moved into place.
        let write_extension = if spec.args.iter().any(|a| a == PI_MCP_EXTENSION) {
            let path = quote_path(PI_MCP_EXTENSION);
            format!(
                "mkdir -p {dir}\nprintf '%s' {src} >{path}.$$\nmv -f {path}.$$ {path}\n",
                dir = quote_path(PI_MCP_EXTENSION.rsplit_once('/').map_or("~", |(d, _)| d)),
                src = quote(PI_MCP_EXTENSION_SOURCE),
            )
        } else {
            String::new()
        };
        // Waits for the PID, but gives up on a recorded exit (the wrapper
        // could not start the harness) or after `LAUNCH_WAIT_TICKS` ticks, so a
        // bad directory or a dead shell fails the launch rather than hanging it.
        format!(
            "set -e\n\
             {LOGIN_PATH}\
             d={d}\n\
             {RUNNING}\
             if acc_running; then echo \"session is already running\" >&2; exit {EXIT_RUNNING}; fi\n\
             mkdir -p \"$d\"\n\
             chmod 700 \"$d\"\n\
             [ -p \"$d/in\" ] || mkfifo \"$d/in\"\n\
             rm -f \"$d/pid\" \"$d/exit\" \"$d/sandbox\"\n\
             rm -rf \"$d/lock\"\n\
             if [ -f \"$d/watch.pid\" ] && [ \"$(cat \"$d/boot\" 2>/dev/null)\" != \"$(acc_boot)\" ]; then rm -f \"$d/watch.pid\" \"$d/watch.tail\"; fi\n\
             acc_boot >\"$d/boot\"\n\
             : >>\"$d/out.ndjson\"\n\
             acc_l=$(wc -c <\"$d/out.ndjson\" | tr -d ' ')\n\
             {write_spec}\
             {write_extension}\
             nohup sh -c {wrapper} \"$d\" </dev/null >/dev/null 2>&1 &\n\
             i=0\n\
             while [ ! -s \"$d/pid\" ]; do\n\
             if [ -s \"$d/exit\" ]; then\n\
             if [ \"$(cat \"$d/exit\")\" = {EXIT_NO_SANDBOX} ]; then\n\
             echo \"sandbox required but not applied: $(cut -d' ' -f2- \"$d/sandbox\" 2>/dev/null)\" >&2\n\
             {SANDBOX_LINE}\
             exit {EXIT_NO_SANDBOX}\n\
             fi\n\
             echo \"harness did not start in {cwd_text}: $(cat \"$d/err\" 2>/dev/null | tail -n 1)\" >&2\n\
             exit {EXIT_NO_CWD}\n\
             fi\n\
             i=$((i + 1))\n\
             if [ \"$i\" -ge {LAUNCH_WAIT_TICKS} ]; then echo \"harness did not report a pid\" >&2; exit 1; fi\n\
             sleep 0.02\n\
             done\n\
             cat \"$d/pid\"\n\
             echo \"L $acc_l\"\n\
             {print_sandbox}",
            wrapper = quote(&wrapper),
            cwd_text = quote(cwd),
            print_sandbox = if spec.sandbox.is_some() { SANDBOX_LINE } else { "" },
        )
    }

    /// Replaces `spec.json` (after the native id or title is known). The
    /// spec travels on stdin, so the secrets it may hold (MCP headers and
    /// env values) never appear on a command line on the host.
    pub fn write_spec_exec(&self, spec_json: &str) -> Exec {
        Exec::with_stdin(
            format!("d={}\n[ -d \"$d\" ] && cat >\"$d/spec.json\"\n", self.dir()),
            format!("{}\n", spec_json.trim()),
        )
    }

    /// Script that streams the log from byte `offset` (0-based) while the
    /// harness runs.
    ///
    /// stdout carries log bytes only, so a client's offset is exactly the
    /// number of bytes it has received. stderr gets one `.` per second as a
    /// heartbeat; the write also notices a dead connection, so followers
    /// never outlive their client. Exits 0 once the harness has exited (the
    /// client then reads the rest with [`SessionDir::read_script`]), or
    /// [`EXIT_NOT_RUNNING`] if it never started.
    pub fn attach_script(&self, offset: u64) -> String {
        let d = self.dir();
        format!(
            "d={d}\n\
             [ -f \"$d/pid\" ] || exit {EXIT_NOT_RUNNING}\n\
             {RUNNING}\
             pid=; acc_running && pid=$p\n\
             tail -c +{start} -f \"$d/out.ndjson\" &\n\
             t=$!\n\
             trap 'kill $t 2>/dev/null' EXIT\n\
             trap 'exit 1' HUP INT TERM\n\
             trap '' PIPE\n\
             while [ -n \"$pid\" ] && kill -0 \"$pid\" 2>/dev/null && kill -0 $t 2>/dev/null; do\n\
             printf . >&2 || exit 1\n\
             sleep 1\n\
             done\n\
             [ -n \"$pid\" ] && kill -0 \"$pid\" 2>/dev/null && exit 1\n\
             exit 0\n",
            start = offset + 1,
        )
    }

    /// Script that prints the log from byte `offset` to its current end.
    pub fn read_script(&self, offset: u64) -> String {
        format!("exec tail -c +{} {}/out.ndjson\n", offset + 1, self.dir())
    }

    /// Path of the session's log, as a shell expression.
    pub fn log_path(&self) -> String {
        format!("{}/out.ndjson", self.dir())
    }

    /// Path of the session's [`crate::watch`] events, as a shell expression.
    pub fn events_path(&self) -> String {
        format!("{}/events.ndjson", self.dir())
    }

    /// The directory, as a shell expression.
    pub(crate) fn dir_expr(&self) -> String {
        self.dir()
    }

    /// Path of the file the exit code is written to, as a shell expression.
    pub fn exit_path(&self) -> String {
        format!("{}/exit", self.dir())
    }

    /// Script whose stdin is forwarded to the harness as it arrives, for
    /// interactive use (`acc script input`) and clients that write whole
    /// lines. [`SessionDir::write_script`] also never forwards a partial
    /// write. Writers are serialized with the session lock; the FIFO is
    /// opened read-write, since a write-only open waits for a reader and
    /// input to a harness that already exited would hang. Exits
    /// [`EXIT_NOT_RUNNING`] when there is no session or it has exited.
    pub fn input_script(&self) -> String {
        let d = self.dir();
        format!(
            "d={d}\n\
             [ -p \"$d/in\" ] || {{ echo 'acc: no such session' >&2; exit {EXIT_NOT_RUNNING}; }}\n\
             {RUNNING}\
             if [ -f \"$d/exit\" ] || {{ [ -f \"$d/pid\" ] && ! acc_running; }}; then echo 'acc: the session has exited' >&2; exit {EXIT_NOT_RUNNING}; fi\n\
             {LOCK}\
             cat 1<>\"$d/in\"\n"
        )
    }

    /// Script that delivers exactly `len` bytes from stdin to the harness,
    /// at most once per `write_id`.
    ///
    /// The bytes are staged in a file and only forwarded once all of them
    /// arrived, so a connection that drops mid-upload never leaves half a
    /// JSON line in the harness's input ([`EXIT_INCOMPLETE`]). A retry with the
    /// same `write_id` after a lost acknowledgement is a no-op. Writers from
    /// several clients are serialized with an atomic `mkdir` lock, since FIFO
    /// writes are only atomic up to PIPE_BUF (512 bytes on macOS) and `flock`
    /// isn't on macOS by default. Exits [`EXIT_NOT_RUNNING`] if the harness is gone.
    ///
    /// `write_id` must match `[A-Za-z0-9_-]+`.
    pub fn write_script(&self, len: usize, write_id: &str) -> String {
        let d = self.dir();
        let id = quote(write_id);
        format!(
            "d={d}\n\
             t=\"$d/w.$$\"\n\
             trap 'rm -f \"$t\"' EXIT\n\
             cat >\"$t\"\n\
             [ \"$(wc -c <\"$t\" | tr -d ' ')\" = {len} ] || exit {EXIT_INCOMPLETE}\n\
             {RUNNING}\
             acc_running || exit {EXIT_NOT_RUNNING}\n\
             {LOCK}\
             trap 'rm -f \"$t\"; rm -rf \"$d/lock\"' EXIT\n\
             grep -qx {id} \"$d/sent\" 2>/dev/null && exit 0\n\
             cat \"$t\" 1<>\"$d/in\"\n\
             echo {id} >>\"$d/sent\"\n"
        )
    }

    /// Script printing `alive <pid> <size>`, `exited <code> <size>`,
    /// `interrupted <size>` (the harness and its wrapper died without
    /// recording an exit: the host rebooted, or they were killed) or
    /// `missing`, where `size` is the log's length in bytes, then for an
    /// exited session an `E` line with the last line it wrote to stderr, and
    /// for a sandboxed session a `B` line. Parse them with [`parse_status`],
    /// [`parse_stderr`] and [`parse_sandbox`].
    pub fn status_script(&self) -> String {
        let d = self.dir();
        format!(
            "d={d}\n\
             {RUNNING}\
             s=$(wc -c <\"$d/out.ndjson\" 2>/dev/null | tr -d ' ' || echo 0)\n\
             if [ -f \"$d/exit\" ]; then echo \"exited $(cat \"$d/exit\") $s\";\n\
             e=$(grep -v '^[[:space:]]*$' \"$d/err\" 2>/dev/null | tail -n 1); [ -n \"$e\" ] && printf 'E %s\\n' \"$e\";\n\
             elif acc_running; then echo \"alive $p $s\";\n\
             elif [ -f \"$d/pid\" ]; then echo \"interrupted $s\";\n\
             else echo missing; fi\n\
             {SANDBOX_LINE}"
        )
    }

    /// Script that asks the harness to exit (SIGTERM). Exits
    /// [`EXIT_NOT_RUNNING`] if it isn't running.
    pub fn stop_script(&self) -> String {
        let d = self.dir();
        format!(
            "d={d}\n\
             {RUNNING}\
             acc_running && kill \"$p\" 2>/dev/null || exit {EXIT_NOT_RUNNING}\n"
        )
    }

    /// Script that stops the harness: TERM, then KILL after `grace_ms`.
    pub fn kill_script(&self, grace_ms: u64) -> String {
        let d = self.dir();
        let tries = grace_ms.div_ceil(100).max(1);
        format!(
            "d={d}\n\
             {RUNNING}\
             if acc_running && kill -TERM \"$p\" 2>/dev/null; then\n\
             i=0; while kill -0 \"$p\" 2>/dev/null && [ $i -lt {tries} ]; do sleep 0.1; i=$((i+1)); done\n\
             kill -KILL \"$p\" 2>/dev/null || true\n\
             fi\n"
        )
    }

    /// Script that deletes the session's directory, unless its harness is
    /// still running ([`EXIT_NOT_RUNNING`] is not an error here; exit 1 is).
    pub fn remove_script(&self) -> String {
        let d = self.dir();
        format!(
            "d={d}\n\
             {RUNNING}\
             acc_running && exit 1\n\
             rm -rf \"$d\"\n"
        )
    }
}

/// Prints `B <what the sandbox applied>` when the session asked for one
/// (see [`parse_sandbox`]).
const SANDBOX_LINE: &str =
    "[ -f \"$d/sandbox\" ] && printf 'B %s\\n' \"$(head -n 1 \"$d/sandbox\")\"; true\n";

/// `acc_boot` prints the host's boot id: Linux's `boot_id`, macOS's
/// `kern.bootsessionuuid`, else `kern.boottime` (the BSDs; nothing where
/// none exists). `acc_running` succeeds when `$d/pid` names a harness that
/// runs now, leaving its PID in `$p`. A PID whose exit was recorded
/// doesn't count, nor one from before the host rebooted: it may belong to
/// another process by now.
///
/// A marker that differs from the host's boot id is not proof of a
/// reboot. `kern.boottime` is a reading of the clock and moves when the
/// clock is adjusted, and markers written from it (by acc up to 0.5.0, and
/// still on the BSDs) stop matching while the harness runs on. So when
/// the marker differs, `acc_holds` asks the process itself: one whose
/// stdin is this session's `in` is the harness, and the marker is brought
/// up to date. A process that merely reuses the PID never has that pipe.
pub(crate) const RUNNING: &str = r#"acc_boot() { cat /proc/sys/kernel/random/boot_id 2>/dev/null || sysctl -n kern.bootsessionuuid 2>/dev/null || sysctl -n kern.boottime 2>/dev/null || true; }
acc_holds() { if [ -e "/proc/$p/fd/0" ]; then acc_n=$(readlink "/proc/$p/fd/0" 2>/dev/null); else acc_n=$({ lsof -a -p "$p" -d 0 -Fn 2>/dev/null || /usr/sbin/lsof -a -p "$p" -d 0 -Fn 2>/dev/null; } | sed -n 's/^n//p' | head -n 1); fi; case "$acc_n" in */"${d##*/}"/in) return 0 ;; esac; return 1; }
acc_running() { [ ! -f "$d/exit" ] || return 1; p=$(cat "$d/pid" 2>/dev/null) && [ -n "$p" ] || return 1; kill -0 "$p" 2>/dev/null || return 1; b=$(cat "$d/boot" 2>/dev/null) || b=; if [ -z "$b" ] || [ "$b" = "$(acc_boot)" ]; then return 0; fi; acc_holds || return 1; acc_boot >"$d/boot" 2>/dev/null; return 0; }
"#;

/// Takes the session's write lock, stealing it from a holder that died
/// (a client whose connection dropped while it was writing).
const LOCK: &str = r#"until mkdir "$d/lock" 2>/dev/null; do
h=$(cat "$d/lock/pid" 2>/dev/null) && [ -n "$h" ] && ! kill -0 "$h" 2>/dev/null && rm -rf "$d/lock"
sleep 0.05
done
echo $$ >"$d/lock/pid"
trap 'rm -rf "$d/lock"' EXIT
trap 'exit 1' HUP INT TERM
"#;

/// `PATH` from the user's login shell, for commands run over SSH exec
/// ([`LOGIN_PATH`]). Falls back to the current `PATH` when the login shell fails.
pub fn login_path_prelude() -> &'static str {
    LOGIN_PATH
}

/// Quotes a path, leaving a leading `~/` for the shell to expand.
pub fn quote_path(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => format!("\"$HOME\"/{}", quote(rest)),
        None if path == "~" => "\"$HOME\"".to_owned(),
        None => quote(path),
    }
}

/// A detached session's status from [`SessionDir::status_script`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Status {
    Alive {
        pid: u32,
        size: u64,
    },
    /// `code` is `None` when the exit code could not be read.
    Exited {
        code: Option<i32>,
        size: u64,
    },
    /// The harness and its wrapper are gone without recording an exit: the
    /// host rebooted, or they were killed. See [`crate::session::Session::revive`].
    Interrupted {
        size: u64,
    },
    Missing,
}

impl Status {
    /// Bytes in the session's log.
    pub fn size(&self) -> u64 {
        match self {
            Status::Alive { size, .. } | Status::Exited { size, .. } | Status::Interrupted { size } => *size,
            Status::Missing => 0,
        }
    }
}

/// Parses the output of [`SessionDir::status_script`].
pub fn parse_status(out: &str) -> Option<Status> {
    let mut parts = out.split_whitespace();
    let num = |s: Option<&str>| s.and_then(|n| n.parse::<u64>().ok());
    match parts.next()? {
        "alive" => Some(Status::Alive {
            pid: parts.next()?.parse().ok()?,
            size: num(parts.next()).unwrap_or(0),
        }),
        "exited" => Some(Status::Exited {
            code: parts.next().and_then(|c| c.parse().ok()),
            size: num(parts.next()).unwrap_or(0),
        }),
        "interrupted" => Some(Status::Interrupted {
            size: num(parts.next()).unwrap_or(0),
        }),
        "missing" => Some(Status::Missing),
        _ => None,
    }
}

/// The last line an exited session wrote to stderr, from the output of
/// [`SessionDir::status_script`] (`opencode acp: server exited unexpectedly`).
pub fn parse_stderr(out: &str) -> Option<String> {
    out.lines()
        .find_map(|l| l.strip_prefix("E "))
        .map(|l| crate::wire::one_line(l, 300))
        .filter(|l| !l.is_empty())
}

/// The log's length before the launch, from the output of
/// [`SessionDir::launch_script_with_spec`]: where this run's output starts.
pub fn parse_log_start(out: &str) -> Option<u64> {
    out.lines()
        .find_map(|l| l.strip_prefix("L "))
        .and_then(|n| n.trim().parse().ok())
}

/// What a sandboxed session's host applied, from the output of
/// [`SessionDir::launch_script_with_spec`] or [`SessionDir::status_script`].
/// `None` when the session didn't ask for a sandbox (or hasn't started).
pub fn parse_sandbox(out: &str) -> Option<crate::sandbox::Applied> {
    out.lines()
        .find_map(|l| l.strip_prefix("B "))
        .and_then(crate::sandbox::Applied::parse)
}

/// One session found by [`list_script`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Listing {
    pub id: String,
    pub status: Status,
    /// The log's last modification, in seconds since the Unix epoch.
    pub modified: Option<u64>,
    /// The `spec.json` line, when the session has one.
    pub spec_json: Option<String>,
}

/// Script listing every detached session on the host. Parse it with [`parse_list`].
pub fn list_script() -> String {
    format!(
        "{RUNNING}\
         for d in \"$HOME\"/{ROOT}/*/; do\n\
         [ -d \"$d\" ] || continue\n\
         d=${{d%/}}; id=${{d##*/}}\n\
         s=$(wc -c <\"$d/out.ndjson\" 2>/dev/null | tr -d ' ')\n\
         m=$(stat -c %Y \"$d/out.ndjson\" 2>/dev/null || stat -f %m \"$d/out.ndjson\" 2>/dev/null || echo -)\n\
         if [ -f \"$d/exit\" ]; then st=\"exited $(cat \"$d/exit\")\";\n\
         elif acc_running; then st=\"alive $p\";\n\
         elif [ -f \"$d/pid\" ]; then st=interrupted;\n\
         else st=missing; fi\n\
         printf 'S\\t%s\\t%s %s\\t%s\\n' \"$id\" \"$st\" \"${{s:-0}}\" \"$m\"\n\
         [ -f \"$d/spec.json\" ] && printf 'J\\t%s\\n' \"$(head -n 1 \"$d/spec.json\")\"\n\
         done; true\n"
    )
}

/// Parses the output of [`list_script`].
pub fn parse_list(out: &str) -> Vec<Listing> {
    let mut list: Vec<Listing> = Vec::new();
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("S\t") {
            let mut f = rest.splitn(3, '\t');
            let (Some(id), Some(status), modified) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            if SessionDir::new(id).is_none() {
                continue;
            }
            list.push(Listing {
                id: id.to_owned(),
                status: parse_status(status).unwrap_or(Status::Missing),
                modified: modified.and_then(|m| m.trim().parse().ok()),
                spec_json: None,
            });
        } else if let Some(json) = line.strip_prefix("J\t")
            && let Some(last) = list.last_mut()
        {
            last.spec_json = Some(json.to_owned());
        }
    }
    list
}

/// A file followed by [`fan_in_script`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FeedEntry {
    /// Tag for this file's lines, `[A-Za-z0-9_.:-]{1,128}`.
    pub key: String,
    /// The file, as a shell expression from [`SessionDir::log_path`] or
    /// [`SessionDir::exit_path`], or an absolute path (quoted here).
    pub path: FeedPath,
    /// Byte offset to resume from.
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum FeedPath {
    /// The log of a detached session.
    SessionLog(String),
    /// The exit-code file of a detached session.
    SessionExit(String),
    /// The events a [`crate::watch`] follower recorded for a detached session.
    SessionEvents(String),
    /// Any file, such as a harness transcript (`~/` is expanded).
    File(String),
}

fn valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

/// One long-running script that follows many line-oriented files at once
/// and prints each line as `<key>\t<line>`. A phone uses one SSH channel
/// for every session on a host instead of one per session, which keeps it
/// under sshd's per-connection session limit.
///
/// Every file's printer writes to the same pipe, and only writes of up to
/// `PIPE_BUF` bytes land whole; a longer line could be cut by another
/// file's. So a long line goes out in pieces that fit, each but the last as
/// `<key>+\t<piece>`, and [`FanInParser`] joins them.
///
/// Closing the channel signals the script, which takes every process it
/// started (its descendants, found with `ps`) down with it. Entries with
/// invalid keys or session ids are skipped.
pub fn fan_in_script(entries: &[FeedEntry]) -> String {
    let mut script = String::from(
        "k() { for c in $(ps -eo pid=,ppid= | awk -v p=\"$1\" '$2 == p { print $1 }'); do echo \"$c\"; k \"$c\"; done; }\n\
         trap 'trap - TERM INT HUP; kill $(k $$) 2>/dev/null' TERM INT HUP\n\
         P=$(getconf PIPE_BUF / 2>/dev/null); case $P in ''|*[!0-9]*) P=512 ;; esac\n\
         f() { tail -c +\"$3\" -F \"$2\" 2>/dev/null | LC_ALL=C awk -v k=\"$1\" -v n=$((P - ${#1} - 3)) \
         '{ s = $0; while (length(s) > n) { print k \"+\\t\" substr(s, 1, n); fflush(); s = substr(s, n + 1) } print k \"\\t\" s; fflush() }'; }\n",
    );
    for e in entries.iter().filter(|e| valid_key(&e.key)) {
        let path = match &e.path {
            FeedPath::SessionLog(id) => SessionDir::new(id).map(|d| d.log_path()),
            FeedPath::SessionExit(id) => SessionDir::new(id).map(|d| d.exit_path()),
            FeedPath::SessionEvents(id) => SessionDir::new(id).map(|d| d.events_path()),
            FeedPath::File(p) => Some(quote_path(p)),
        };
        if let Some(path) = path {
            script.push_str(&format!("f {} {path} {} &\n", e.key, e.offset + 1));
        }
    }
    script.push_str("wait\n");
    script
}

/// Splits [`fan_in_script`] output back into per-file lines and tracks
/// each file's offset, so a restarted script resumes without loss.
#[derive(Debug, Default)]
pub struct FanInParser {
    buf: Vec<u8>,
    offsets: std::collections::HashMap<String, u64>,
    /// Pieces of each file's line still being printed.
    partial: std::collections::HashMap<String, Vec<u8>>,
}

/// One line of one followed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanInLine {
    pub key: String,
    /// The line's bytes, newline included, exactly as in the file.
    pub bytes: Vec<u8>,
    /// The file offset just past this line.
    pub offset: u64,
}

impl FanInParser {
    /// Starts tracking from the entries' offsets.
    pub fn new(entries: &[FeedEntry]) -> Self {
        Self {
            buf: Vec::new(),
            offsets: entries.iter().map(|e| (e.key.clone(), e.offset)).collect(),
            partial: std::collections::HashMap::new(),
        }
    }

    pub fn offset(&self, key: &str) -> Option<u64> {
        self.offsets.get(key).copied()
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<FanInLine> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(pos) = self.buf[start..].iter().position(|&b| b == b'\n') {
            let line = &self.buf[start..start + pos];
            start += pos + 1;
            let Some(tab) = line.iter().position(|&b| b == b'\t') else {
                continue;
            };
            let Ok(key) = std::str::from_utf8(&line[..tab]) else {
                continue;
            };
            if let Some(key) = key.strip_suffix('+') {
                let piece = &line[tab + 1..];
                self.partial
                    .entry(key.to_owned())
                    .or_default()
                    .extend_from_slice(piece);
                continue;
            }
            let mut body = self.partial.remove(key).unwrap_or_default();
            body.extend_from_slice(&line[tab + 1..]);
            body.push(b'\n');
            let offset = self.offsets.entry(key.to_owned()).or_insert(0);
            *offset += body.len() as u64;
            out.push(FanInLine {
                key: key.to_owned(),
                bytes: body,
                offset: *offset,
            });
        }
        self.buf.drain(..start);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::Harness;

    #[test]
    fn rejects_unsafe_ids() {
        assert!(SessionDir::new("../etc").is_none());
        assert!(SessionDir::new("").is_none());
        assert!(SessionDir::new("a b").is_none());
        assert!(SessionDir::new("s_01-abc").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn input_to_an_exited_session_does_not_hang() {
        let home = std::env::temp_dir().join(format!("acc-input-{}", std::process::id()));
        let d = home.join(ROOT).join("s1");
        std::fs::create_dir_all(&d).unwrap();
        // A hang fails the test after 5s (no GNU `timeout` on macOS).
        let run = |script: String| {
            let mut child = std::process::Command::new("sh")
                .args(["-c", &script])
                .env("HOME", &home)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return status.code();
                }
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("script hung: {script}");
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let dir = SessionDir::new("s1").unwrap();
        assert_eq!(run(format!("mkfifo {}", d.join("in").display())), Some(0));
        // No reader and no exit file yet: still returns (read-write open).
        assert_eq!(run(dir.input_script()), Some(0));
        std::fs::write(d.join("exit"), "1\n").unwrap();
        assert_eq!(run(dir.input_script()), Some(EXIT_NOT_RUNNING as i32));
        assert!(!d.join("lock").exists(), "the lock is released");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn launch_script_quotes_cwd_and_opens_fifo_read_write() {
        let dir = SessionDir::new("s1").expect("valid id");
        let script = dir.launch_script(&Harness::Pi.launch(None), "/tmp/my project");
        assert!(script.contains("mkfifo"));
        assert!(script.contains("<>"));
        assert!(script.contains("PI_PROGRAM_STATUS=1"));
        assert!(script.contains("my project"));
    }

    #[test]
    fn status_and_list_parse() {
        assert_eq!(
            parse_status("alive 42 1000\n"),
            Some(Status::Alive { pid: 42, size: 1000 })
        );
        assert_eq!(
            parse_status("exited 0 7"),
            Some(Status::Exited {
                code: Some(0),
                size: 7
            })
        );
        assert_eq!(
            parse_status("exited - 7"),
            Some(Status::Exited { code: None, size: 7 })
        );
        assert_eq!(parse_status("missing"), Some(Status::Missing));
        let list = parse_list(
            "S\ta1\talive 9 12\t1700000000\nJ\t{\"id\":\"a1\"}\nS\t../x\tmissing 0\t-\nS\tb2\texited 1 3\t-\n",
        );
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].spec_json.as_deref(), Some("{\"id\":\"a1\"}"));
        assert_eq!(list[0].modified, Some(1_700_000_000));
        assert_eq!(
            list[1].status,
            Status::Exited {
                code: Some(1),
                size: 3
            }
        );
    }

    #[test]
    fn fan_in_parser_tracks_offsets_across_chunks() {
        let mut p = FanInParser::new(&[FeedEntry {
            key: "a".into(),
            path: FeedPath::SessionLog("a".into()),
            offset: 10,
        }]);
        assert!(p.feed(b"a\t{\"x\"").is_empty());
        let lines = p.feed(b":1}\nb\thi\n");
        assert_eq!(lines[0].bytes, b"{\"x\":1}\n");
        assert_eq!(lines[0].offset, 18);
        assert_eq!((lines[1].key.as_str(), lines[1].offset), ("b", 3));
    }

    #[test]
    fn fan_in_parser_joins_the_pieces_of_a_long_line() {
        let mut p = FanInParser::default();
        let lines = p.feed(b"a+\t{\"x\"\nb\tother\na+\t:12\na\t3}\n");
        assert_eq!(lines.len(), 2);
        assert_eq!(
            (lines[0].key.as_str(), &lines[0].bytes[..]),
            ("b", &b"other\n"[..])
        );
        assert_eq!(
            (lines[1].key.as_str(), &lines[1].bytes[..]),
            ("a", &b"{\"x\":123}\n"[..])
        );
        assert_eq!(lines[1].offset, 10);
    }

    #[test]
    fn attach_offset_is_one_based_for_tail() {
        let dir = SessionDir::new("s1").expect("valid id");
        assert!(dir.attach_script(0).contains("tail -c +1 -f"));
        assert!(dir.attach_script(100).contains("tail -c +101 -f"));
    }
}

/// End-to-end check of the scripts with a real `sh`. Unix only.
#[cfg(all(test, unix))]
#[allow(clippy::expect_used)]
mod sh_tests {
    use super::*;
    use crate::harness::{LaunchSpec, Protocol};
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn sh(home: &std::path::Path, script: &str, stdin: &[u8]) -> String {
        sh_code(home, script, stdin).0
    }

    fn sh_code(home: &std::path::Path, script: &str, stdin: &[u8]) -> (String, Option<i32>) {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(stdin)
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::BrokenPipe {
                    Ok(())
                } else {
                    Err(e)
                }
            })
            .expect("write");
        let out = child.wait_with_output().expect("wait");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            out.status.code(),
        )
    }

    fn wait_for(path: &std::path::Path, lines: usize) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut content = String::new();
        while Instant::now() < deadline {
            content = std::fs::read_to_string(path).unwrap_or_default();
            if content.lines().count() >= lines {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        content
    }

    #[test]
    fn launch_fails_fast_when_the_directory_is_missing() {
        let home = std::env::temp_dir().join(format!("acc-test-nocwd-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("nocwd").expect("valid id");
        let spec = LaunchSpec {
            program: "cat".into(),
            args: vec![],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        let missing = home.join("no-such-directory");
        let started = Instant::now();
        let (out, code) = sh_code(&home, &dir.launch_script(&spec, &missing.to_string_lossy()), b"");
        assert_eq!(code, Some(EXIT_NO_CWD as i32), "stdout: {out}");
        assert!(started.elapsed() < Duration::from_secs(5), "launch hung");
        assert!(out.trim().is_empty(), "no pid may be printed: {out}");
        let listed = parse_list(&sh(&home, &list_script(), b""));
        assert_eq!(listed.len(), 1);
        assert!(
            matches!(listed[0].status, Status::Exited { .. }),
            "{:?}",
            listed[0].status
        );
    }

    /// Launches `sh -c script` sandboxed in a fresh `HOME` (outside the
    /// temporary directory, which the sandbox leaves writable), with `path`
    /// first on `PATH`, and waits for it to exit.
    fn sandboxed(name: &str, script: &str, path: Option<&std::path::Path>) -> (std::path::PathBuf, String) {
        let home = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("acc-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("work")).expect("mkdir");
        std::fs::create_dir_all(home.join(".ssh")).expect("mkdir");
        std::fs::write(home.join(".ssh/id_test"), "KEY").expect("write");
        let dir = SessionDir::new(name).expect("valid id");
        let mut spec = LaunchSpec {
            program: "sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        spec.sandbox = Some(crate::sandbox::rules(
            crate::harness::Harness::Pi,
            &crate::sandbox::Sandbox::default(),
        ));
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(dir.launch_script(&spec, &home.join("work").to_string_lossy()))
            .env("HOME", &home)
            // No login shell: keep this `PATH`.
            .env("SHELL", "/nonexistent");
        if let Some(p) = path {
            cmd.env(
                "PATH",
                format!("{}:{}", p.display(), std::env::var("PATH").unwrap_or_default()),
            );
        }
        let out = cmd.output().expect("sh");
        let launched = String::from_utf8_lossy(&out.stdout).into_owned();
        let exit = wait_for(&home.join(ROOT).join(name).join("exit"), 1);
        assert_eq!(exit.trim(), "0", "launch: {launched}");
        (home, launched)
    }

    #[test]
    fn sandboxed_harness_writes_only_its_workspace() {
        if !crate::sandbox::sh_tests::host_can_sandbox() {
            eprintln!("skipped: this host can't sandbox");
            return;
        }
        let (home, launched) = sandboxed(
            "sbx",
            "touch \"$PWD/ok\"; touch ~/acc-escape; cat ~/.ssh/id_test; true",
            None,
        );
        let d = home.join(ROOT).join("sbx");
        assert!(home.join("work/ok").exists());
        assert!(!home.join("acc-escape").exists());
        assert!(
            !std::fs::read_to_string(d.join("out.ndjson"))
                .unwrap_or_default()
                .contains("KEY")
        );
        let applied = std::fs::read_to_string(d.join("sandbox")).unwrap_or_default();
        let expected = if cfg!(target_os = "macos") {
            "seatbelt"
        } else {
            "bwrap"
        };
        assert_eq!(applied.trim(), expected);
        assert_eq!(parse_sandbox(&launched), crate::sandbox::Applied::parse(expected));
        let status = sh(&home, &SessionDir::new("sbx").expect("id").status_script(), b"");
        assert!(
            matches!(parse_status(&status), Some(Status::Exited { code: Some(0), .. })),
            "{status}"
        );
        assert_eq!(parse_sandbox(&status), crate::sandbox::Applied::parse(expected));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn harness_runs_unconfined_when_the_sandbox_fails() {
        let fakes = std::env::temp_dir().join(format!("acc-test-fakes-{}", std::process::id()));
        std::fs::create_dir_all(&fakes).expect("mkdir");
        for tool in ["bwrap", "sandbox-exec"] {
            let p = fakes.join(tool);
            std::fs::write(&p, "#!/bin/sh\necho 'no user namespaces' >&2\nexit 1\n").expect("write");
            let _ = Command::new("chmod").arg("+x").arg(&p).status();
        }
        let (home, launched) = sandboxed("sbxnone", "touch ~/escaped", Some(&fakes));
        assert!(home.join("escaped").exists(), "the harness still ran");
        let Some(crate::sandbox::Applied::None { reason }) = parse_sandbox(&launched) else {
            panic!("{launched}")
        };
        assert!(reason.contains("no user namespaces"), "{reason}");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&fakes);
    }

    #[test]
    fn a_required_sandbox_that_fails_refuses_to_start_the_harness() {
        let fakes = std::env::temp_dir().join(format!("acc-test-fakes-req-{}", std::process::id()));
        std::fs::create_dir_all(&fakes).expect("mkdir");
        for tool in ["bwrap", "sandbox-exec"] {
            let p = fakes.join(tool);
            std::fs::write(&p, "#!/bin/sh\necho 'no user namespaces' >&2\nexit 1\n").expect("write");
            let _ = Command::new("chmod").arg("+x").arg(&p).status();
        }
        let home = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("acc-test-sbxreq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("work")).expect("mkdir");
        let dir = SessionDir::new("sbxreq").expect("valid id");
        let mut rules =
            crate::sandbox::rules(crate::harness::Harness::Pi, &crate::sandbox::Sandbox::default());
        rules.required = true;
        let spec = LaunchSpec {
            program: "sh".into(),
            args: vec!["-c".into(), "touch ~/escaped".into()],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: Some(rules),
        };
        let out = Command::new("sh")
            .arg("-c")
            .arg(dir.launch_script(&spec, &home.join("work").to_string_lossy()))
            .env("HOME", &home)
            .env("SHELL", "/nonexistent")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    fakes.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .output()
            .expect("sh");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(EXIT_NO_SANDBOX as i32),
            "{stdout}{stderr}"
        );
        assert!(stderr.contains("sandbox required but not applied"), "{stderr}");
        assert!(stderr.contains("no user namespaces"), "{stderr}");
        assert!(
            matches!(parse_sandbox(&stdout), Some(crate::sandbox::Applied::None { .. })),
            "{stdout}"
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(!home.join("escaped").exists(), "the harness ran unconfined");
        let listed = parse_list(&sh(&home, &list_script(), b""));
        assert!(
            matches!(listed[0].status, Status::Exited { code: Some(7), .. }),
            "{:?}",
            listed[0].status
        );
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&fakes);
    }

    #[test]
    fn launch_exec_writes_the_mcp_config_privately_from_stdin() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("acc-test-mcpcfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("mcpcfg").expect("valid id");
        let arg = format!("--mcp-config={}", dir.mcp_config_path());
        let spec = LaunchSpec {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "printf '%s' \"$1\" >\"$HOME/arg\"; cat \"${1#--mcp-config=}\" >\"$HOME/seen\"".into(),
                "sh".into(),
                arg,
            ],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        let config = r#"{"mcpServers":{"p":{"type":"http","url":"https://x","headers":{"A":"secret"}}}}"#;
        let exec = dir.launch_exec(&spec, "~", Some("{\"id\":\"mcpcfg\"}"), Some(config));
        assert!(!exec.script.contains("secret"), "{}", exec.script);
        let (_, code) = sh_code(&home, &exec.script, &exec.stdin);
        assert_eq!(code, Some(0));
        let d = home.join(ROOT).join("mcpcfg");
        wait_for(&d.join("exit"), 1);
        let file = d.join("mcp.json");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), config);
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&d), 0o700);
        assert_eq!(
            std::fs::read_to_string(d.join("spec.json")).unwrap(),
            "{\"id\":\"mcpcfg\"}\n"
        );
        // The harness got the path with `~` expanded, and could read it.
        assert_eq!(
            std::fs::read_to_string(home.join("arg")).unwrap(),
            format!("--mcp-config={}", file.display())
        );
        assert_eq!(std::fs::read_to_string(home.join("seen")).unwrap(), config);
        // Without a spec or a config nothing travels on stdin.
        assert!(dir.launch_exec(&spec, "~", None, None).stdin.is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_spec_travels_on_stdin_without_an_mcp_config_and_on_rewrite() {
        let home = std::env::temp_dir().join(format!("acc-test-specin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("specin").expect("valid id");
        let spec = LaunchSpec {
            program: "true".into(),
            args: vec![],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        let json = r#"{"id":"specin","q":"it's","h":{"A":"secret"}}"#;
        let exec = dir.launch_exec(&spec, "~", Some(json), None);
        assert!(!exec.script.contains("secret"), "{}", exec.script);
        let (_, code) = sh_code(&home, &exec.script, &exec.stdin);
        assert_eq!(code, Some(0));
        let d = home.join(ROOT).join("specin");
        wait_for(&d.join("exit"), 1);
        assert_eq!(
            std::fs::read_to_string(d.join("spec.json")).unwrap(),
            format!("{json}\n")
        );
        assert!(!d.join("mcp.json").exists());
        let json = r#"{"id":"specin","native_id":"n","h":{"A":"secret2"}}"#;
        let write = dir.write_spec_exec(json);
        assert!(!write.script.contains("secret2"), "{}", write.script);
        let (_, code) = sh_code(&home, &write.script, &write.stdin);
        assert_eq!(code, Some(0));
        assert_eq!(
            std::fs::read_to_string(d.join("spec.json")).unwrap(),
            format!("{json}\n")
        );
        // Once the session's files are gone it writes nothing.
        let gone = SessionDir::new("specgone").expect("valid id");
        let write = gone.write_spec_exec(json);
        let _ = sh_code(&home, &write.script, &write.stdin);
        assert!(!home.join(ROOT).join("specgone").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_launch_naming_the_pi_extension_writes_it() {
        let home = std::env::temp_dir().join(format!("acc-test-pimcp-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("pimcp").expect("valid id");
        let spec = |args: Vec<String>| LaunchSpec {
            program: "true".into(),
            args,
            env: vec![],
            protocol: Protocol::PiRpc,
            sandbox: None,
        };
        let file = home.join(".acc/pi/session-mcp.ts");
        sh(&home, &dir.launch_script(&spec(vec![]), "/"), b"");
        assert!(!file.exists(), "only a launch that names it");
        let args = vec!["-e".into(), PI_MCP_EXTENSION.into()];
        for _ in 0..2 {
            sh(&home, &dir.launch_script(&spec(args.clone()), "/"), b"");
            let text = std::fs::read_to_string(&file).expect("written");
            assert_eq!(text, PI_MCP_EXTENSION_SOURCE);
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn writes_are_whole_and_at_most_once() {
        let home = std::env::temp_dir().join(format!("acc-test-w-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("w").expect("valid id");
        let spec = LaunchSpec {
            program: "cat".into(),
            args: vec![],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        sh(
            &home,
            &dir.launch_script_with_spec(&spec, "/", Some("{\"cwd\":\"/\"}")),
            b"",
        );
        let log = home.join(ROOT).join("w/out.ndjson");

        // A truncated upload is refused and nothing reaches the harness.
        let (_, code) = sh_code(&home, &dir.write_script(10, "a"), b"{\"n\":");
        assert_eq!(code, Some(EXIT_INCOMPLETE as i32));
        // The same write id twice is delivered once.
        for _ in 0..2 {
            let (_, code) = sh_code(&home, &dir.write_script(8, "b"), b"{\"n\":1}\n");
            assert_eq!(code, Some(0));
        }
        sh(&home, &dir.write_script(8, "c"), b"{\"n\":2}\n");
        assert_eq!(wait_for(&log, 2), "{\"n\":1}\n{\"n\":2}\n");

        // The follower replays from an offset and ends when the harness exits.
        let listed = parse_list(&sh(&home, &list_script(), b""));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status.size(), 16);
        assert_eq!(listed[0].spec_json.as_deref(), Some("{\"cwd\":\"/\"}"));
        assert_eq!(sh_code(&home, &dir.stop_script(), b"").1, Some(0));
        let (out, code) = sh_code(&home, &dir.attach_script(8), b"");
        assert_eq!(code, Some(0));
        assert!("{\"n\":2}\n".starts_with(&out), "{out:?}");
        assert_eq!(sh(&home, &dir.read_script(8), b""), "{\"n\":2}\n");
        assert!(matches!(
            parse_status(&sh(&home, &dir.status_script(), b"")),
            Some(Status::Exited { size: 16, .. })
        ));
        let (_, code) = sh_code(&home, &dir.write_script(1, "d"), b"x");
        assert_eq!(code, Some(EXIT_NOT_RUNNING as i32));
        assert_eq!(sh_code(&home, &dir.remove_script(), b"").1, Some(0));
        assert!(parse_list(&sh(&home, &list_script(), b"")).is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn echo_harness_survives_writer_disconnects() {
        let home = std::env::temp_dir().join(format!("acc-test-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("echo").expect("valid id");
        // `cat` stands in for a harness: it echoes each input line to the log.
        let spec = LaunchSpec {
            program: "cat".into(),
            args: vec![],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        let pid = sh(&home, &dir.launch_script(&spec, "/"), b"");
        assert!(!pid.trim().is_empty());

        // Two separate writers, as if a client disconnected and reconnected.
        sh(&home, &dir.input_script(), b"{\"n\":1}\n");
        sh(&home, &dir.input_script(), b"{\"n\":2}\n");

        let log = home.join(ROOT).join("echo/out.ndjson");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut content = String::new();
        while Instant::now() < deadline {
            content = std::fs::read_to_string(&log).unwrap_or_default();
            if content.lines().count() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(content, "{\"n\":1}\n{\"n\":2}\n");
        assert!(sh(&home, &dir.status_script(), b"").starts_with("alive"));

        let _ = Command::new("kill")
            .arg(pid.lines().next().unwrap_or_default())
            .status();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn status_reports_the_last_stderr_line_of_a_failed_harness() {
        let home = std::env::temp_dir().join(format!("acc-test-err-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("err").expect("valid id");
        let spec = LaunchSpec {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "echo starting >&2; echo 'opencode acp: server exited unexpectedly' >&2; echo >&2; exit 1"
                    .into(),
            ],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        let _ = sh(&home, &dir.launch_script_with_spec(&spec, "~", None), b"");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut out = String::new();
        while Instant::now() < deadline {
            out = sh(&home, &dir.status_script(), b"");
            if out.starts_with("exited") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            matches!(parse_status(&out), Some(Status::Exited { code: Some(1), .. })),
            "{out}"
        );
        assert_eq!(
            parse_stderr(&out).as_deref(),
            Some("opencode acp: server exited unexpectedly")
        );
        assert_eq!(parse_stderr("exited 0 3\n"), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn pi_stderr_goes_to_the_log_and_the_err_file() {
        let home = std::env::temp_dir().join(format!("acc-test-pierr-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("pierr").expect("valid id");
        let spec = LaunchSpec {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "echo '{\"type\":\"a\"}'; echo 'Warning: Could not restore model x/y. Using a/b' >&2; \
                 echo '{\"type\":\"b\"}'; echo 'Error: gone' >&2; exit 1"
                    .into(),
            ],
            env: vec![],
            protocol: Protocol::PiRpc,
            sandbox: None,
        };
        let _ = sh(&home, &dir.launch_script_with_spec(&spec, "~", None), b"");
        let session = home.join(ROOT).join("pierr");
        let log = wait_for(&session.join("out.ndjson"), 4);
        let mut lines: Vec<&str> = log.lines().collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            [
                "Error: gone",
                "Warning: Could not restore model x/y. Using a/b",
                "{\"type\":\"a\"}",
                "{\"type\":\"b\"}",
            ],
            "{log}"
        );
        assert_eq!(
            wait_for(&session.join("err"), 2),
            "Warning: Could not restore model x/y. Using a/b\nError: gone\n"
        );
        let out = sh(&home, &dir.status_script(), b"");
        assert!(
            matches!(parse_status(&out), Some(Status::Exited { code: Some(1), .. })),
            "{out}"
        );
        assert_eq!(parse_stderr(&out).as_deref(), Some("Error: gone"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn spec_list_status_kill_and_remove() {
        let home = std::env::temp_dir().join(format!("acc-test-list-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("lst").expect("valid id");
        let spec = LaunchSpec {
            program: "cat".into(),
            args: vec![],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        let pid = sh(
            &home,
            &dir.launch_script_with_spec(&spec, "~", Some("{\"id\":\"lst\",\"q\":\"it's\"}")),
            b"",
        );
        sh(&home, &dir.input_script(), b"0123456789\n");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && !matches!(
                parse_status(&sh(&home, &dir.status_script(), b"")),
                Some(Status::Alive { size: 11, .. })
            )
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            parse_status(&sh(&home, &dir.status_script(), b"")),
            Some(Status::Alive {
                pid: pid.lines().next().expect("pid line").parse().expect("pid"),
                size: 11
            })
        );
        let list = parse_list(&sh(&home, &list_script(), b""));
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].spec_json.as_deref(),
            Some("{\"id\":\"lst\",\"q\":\"it's\"}")
        );

        sh(&home, &dir.kill_script(1_000), b"");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && matches!(
                parse_status(&sh(&home, &dir.status_script(), b"")),
                Some(Status::Alive { .. })
            )
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(matches!(
            parse_status(&sh(&home, &dir.status_script(), b"")),
            Some(Status::Exited { size: 11, .. })
        ));
        sh(&home, &dir.remove_script(), b"");
        assert!(parse_list(&sh(&home, &list_script(), b"")).is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_reboot_interrupts_the_session_and_a_relaunch_appends_to_its_log() {
        let home = std::env::temp_dir().join(format!("acc-test-reboot-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("rb").expect("valid id");
        let d = home.join(ROOT).join("rb");
        let spec = LaunchSpec {
            program: "cat".into(),
            args: vec![],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        let out = sh(&home, &dir.launch_script(&spec, "~"), b"");
        assert_eq!(parse_log_start(&out), Some(0));
        assert!(d.join("boot").exists(), "the boot id is recorded");
        let (_, code) = sh_code(&home, &dir.launch_script(&spec, "~"), b"");
        assert_eq!(
            code,
            Some(EXIT_RUNNING as i32),
            "a running session isn't launched twice"
        );
        sh(&home, &dir.input_script(), b"before\n");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && parse_status(&sh(&home, &dir.status_script(), b"")).map(|s| s.size()) != Some(7)
        {
            std::thread::sleep(Duration::from_millis(20));
        }

        // A reboot: the wrapper and the harness die without recording an
        // exit, and the PID now belongs to another process (this test).
        sh(
            &home,
            &format!(
                "p=$(cat {pid}); w=$(ps -o ppid= -p \"$p\" | tr -d ' '); kill -KILL \"$w\" \"$p\"",
                pid = d.join("pid").display()
            ),
            b"",
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            parse_status(&sh(&home, &dir.status_script(), b"")),
            Some(Status::Interrupted { size: 7 })
        );
        std::fs::write(d.join("pid"), format!("{}\n", std::process::id())).expect("pid");
        std::fs::write(d.join("boot"), "an-earlier-boot\n").expect("boot");
        assert_eq!(
            parse_status(&sh(&home, &dir.status_script(), b"")),
            Some(Status::Interrupted { size: 7 }),
            "a PID from before the reboot is not this session's"
        );
        assert!(matches!(
            parse_list(&sh(&home, &list_script(), b""))[0].status,
            Status::Interrupted { size: 7 }
        ));
        let (_, code) = sh_code(&home, &dir.stop_script(), b"");
        assert_eq!(
            code,
            Some(EXIT_NOT_RUNNING as i32),
            "stop leaves the other process alone"
        );
        let (_, code) = sh_code(&home, &dir.write_script(3, "w1"), b"hi\n");
        assert_eq!(code, Some(EXIT_NOT_RUNNING as i32));
        let (_, code) = sh_code(&home, &dir.input_script(), b"hi\n");
        assert_eq!(code, Some(EXIT_NOT_RUNNING as i32));
        // Followers stop at once, and clients read the rest of the log.
        assert_eq!(sh_code(&home, &dir.attach_script(0), b"").1, Some(0));

        // Relaunched under the same id: this run's output starts after the last.
        let out = sh(&home, &dir.launch_script(&spec, "~"), b"");
        assert_eq!(parse_log_start(&out), Some(7));
        sh(&home, &dir.input_script(), b"after\n");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && parse_status(&sh(&home, &dir.status_script(), b"")).map(|s| s.size()) != Some(13)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(matches!(
            parse_status(&sh(&home, &dir.status_script(), b"")),
            Some(Status::Alive { size: 13, .. })
        ));
        assert_eq!(sh(&home, &dir.read_script(0), b""), "before\nafter\n");
        sh(&home, &dir.kill_script(1_000), b"");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// macOS's `kern.boottime` is a clock reading that moves whenever the
    /// clock is adjusted, so a marker made from it stops matching while
    /// the harness runs on. The harness is still this session's: it reads
    /// the session's pipe. It stays alive, can't be launched twice, and
    /// can be stopped.
    #[test]
    fn a_running_harness_outlives_a_boot_marker_that_moved() {
        let home = std::env::temp_dir().join(format!("acc-test-marker-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let dir = SessionDir::new("mk").expect("valid id");
        let d = home.join(ROOT).join("mk");
        let spec = LaunchSpec {
            program: "cat".into(),
            args: vec![],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        sh(&home, &dir.launch_script(&spec, "~"), b"");
        let pid = std::fs::read_to_string(d.join("pid")).expect("pid");
        let moved = "{ sec = 1789839719, usec = 365018 } Sat Sep 19 19:41:59 2026\n";
        std::fs::write(d.join("boot"), moved).expect("boot");

        assert!(
            matches!(
                parse_status(&sh(&home, &dir.status_script(), b"")),
                Some(Status::Alive { .. })
            ),
            "the harness still reads the session's pipe"
        );
        let healed = std::fs::read_to_string(d.join("boot")).expect("boot");
        assert_ne!(healed, moved, "the marker is brought up to date");
        assert!(matches!(
            parse_list(&sh(&home, &list_script(), b""))[0].status,
            Status::Alive { .. }
        ));

        // Not launched twice, even when the marker has moved again.
        std::fs::write(d.join("boot"), moved).expect("boot");
        let (_, code) = sh_code(&home, &dir.launch_script(&spec, "~"), b"");
        assert_eq!(code, Some(EXIT_RUNNING as i32));
        assert_eq!(std::fs::read_to_string(d.join("pid")).expect("pid"), pid);

        // Input reaches it and it can be stopped.
        std::fs::write(d.join("boot"), moved).expect("boot");
        assert_eq!(sh_code(&home, &dir.input_script(), b"hi\n").1, Some(0));
        std::fs::write(d.join("boot"), moved).expect("boot");
        sh(&home, &dir.kill_script(1_000), b"");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !d.join("exit").exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(matches!(
            parse_status(&sh(&home, &dir.status_script(), b"")),
            Some(Status::Exited { .. })
        ));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Only the session's own pipe vouches for a harness. A live process
    /// reading another session's `in` (here one whose id ends like this
    /// one's) is not this session's harness, and its marker stays as is.
    #[test]
    fn another_sessions_harness_does_not_vouch_for_a_moved_marker() {
        let home = std::env::temp_dir().join(format!("acc-test-xmark-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let spec = LaunchSpec {
            program: "cat".into(),
            args: vec![],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        let other = SessionDir::new("xk").expect("valid id");
        sh(&home, &other.launch_script(&spec, "~"), b"");
        let other_pid = std::fs::read_to_string(home.join(ROOT).join("xk/pid")).expect("pid");

        let dir = SessionDir::new("k").expect("valid id");
        let d = home.join(ROOT).join("k");
        sh(&home, &dir.launch_script(&spec, "~"), b"");
        sh(&home, &dir.kill_script(1_000), b"");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !d.join("exit").exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Its harness gone without a recorded exit, and its PID now names
        // the other session's harness.
        std::fs::remove_file(d.join("exit")).expect("exit");
        std::fs::write(d.join("pid"), &other_pid).expect("pid");
        let moved = "{ sec = 1789839719, usec = 365018 } Sat Sep 19 19:41:59 2026\n";
        std::fs::write(d.join("boot"), moved).expect("boot");

        assert!(matches!(
            parse_status(&sh(&home, &dir.status_script(), b"")),
            Some(Status::Interrupted { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(d.join("boot")).expect("boot"),
            moved,
            "an unproven marker is not rewritten"
        );
        let (_, code) = sh_code(&home, &dir.stop_script(), b"");
        assert_eq!(code, Some(EXIT_NOT_RUNNING as i32));
        assert!(matches!(
            parse_status(&sh(&home, &other.status_script(), b"")),
            Some(Status::Alive { .. })
        ));

        sh(&home, &other.kill_script(1_000), b"");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The marker is the host's boot id, not a reading of its clock.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_boot_marker_on_macos_is_the_boot_session_uuid() {
        let home = std::env::temp_dir().join(format!("acc-test-bootid-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let boot = sh(&home, &format!("{RUNNING}acc_boot"), b"");
        let uuid = sh(&home, "sysctl -n kern.bootsessionuuid", b"");
        assert!(!uuid.trim().is_empty());
        assert_eq!(boot, uuid);
        assert!(!boot.contains("sec ="), "{boot}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn fan_in_follows_files_from_offsets_and_dies_with_its_channel() {
        let home = std::env::temp_dir().join(format!("acc-test-fan-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let a = home.join("a.jsonl");
        let b = home.join("b b.jsonl");
        std::fs::write(&a, "{\"a\":0}\n{\"a\":1}\n").expect("write");
        std::fs::write(&b, "{\"b\":0}\n").expect("write");
        let entries = [
            FeedEntry {
                key: "ka".into(),
                path: FeedPath::File(a.display().to_string()),
                offset: 8,
            },
            FeedEntry {
                key: "kb".into(),
                path: FeedPath::File(b.display().to_string()),
                offset: 0,
            },
        ];
        let mut child = Command::new("sh");
        // Its own process group, as sshd gives every session.
        std::os::unix::process::CommandExt::process_group(&mut child, 0);
        let mut child = child
            .arg("-c")
            .arg(fan_in_script(&entries))
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut stdout = child.stdout.take().expect("stdout");
        let reader = std::thread::spawn(move || {
            let mut parser = FanInParser::new(&entries);
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while got.len() < 3 {
                let n = std::io::Read::read(&mut stdout, &mut buf).expect("read");
                if n == 0 {
                    break;
                }
                got.extend(parser.feed(&buf[..n]));
            }
            (got, parser.offset("ka"))
        });
        std::thread::sleep(Duration::from_millis(300));
        let mut f = std::fs::OpenOptions::new().append(true).open(&b).expect("open");
        f.write_all(b"{\"b\":1}\n").expect("append");
        let (got, ka) = reader.join().expect("join");
        let mut lines: Vec<(String, String)> = got
            .iter()
            .map(|l| (l.key.clone(), String::from_utf8_lossy(&l.bytes).trim().to_owned()))
            .collect();
        lines.sort();
        assert_eq!(
            lines,
            [
                ("ka".to_owned(), "{\"a\":1}".to_owned()),
                ("kb".to_owned(), "{\"b\":0}".to_owned()),
                ("kb".to_owned(), "{\"b\":1}".to_owned()),
            ]
        );
        assert_eq!(ka, Some(16));
        // Closing the channel: TERM the script; its tails must go too.
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .status();
        let _ = child.wait();
        std::thread::sleep(Duration::from_millis(200));
        let ps = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "ps -eo args | grep -F {} | grep -v grep || true",
                quote(&b.display().to_string())
            ))
            .output()
            .expect("ps");
        assert!(
            String::from_utf8_lossy(&ps.stdout).trim().is_empty(),
            "tail left running"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn fan_in_keeps_long_lines_whole_while_other_files_write() {
        let home = std::env::temp_dir().join(format!("acc-test-fan-long-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let long: String = (0..200)
            .map(|i| format!("{{\"i\":{i},\"pad\":\"{}é\"}}\n", "a".repeat(20_000 + i)))
            .collect();
        let short: String = (0..20_000).map(|i| format!("{{\"i\":{i}}}\n")).collect();
        let (a, b) = (home.join("a.jsonl"), home.join("b.jsonl"));
        std::fs::write(&a, &long).expect("write");
        std::fs::write(&b, &short).expect("write");
        let entries = [
            FeedEntry {
                key: "ka".into(),
                path: FeedPath::File(a.display().to_string()),
                offset: 0,
            },
            FeedEntry {
                key: "kb".into(),
                path: FeedPath::File(b.display().to_string()),
                offset: 0,
            },
        ];
        let mut child = Command::new("sh");
        std::os::unix::process::CommandExt::process_group(&mut child, 0);
        let mut child = child
            .arg("-c")
            .arg(fan_in_script(&entries))
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut stdout = child.stdout.take().expect("stdout");
        let want = (long.len(), short.len());
        let reader = std::thread::spawn(move || {
            let mut parser = FanInParser::new(&entries);
            let (mut got_a, mut got_b) = (Vec::new(), Vec::new());
            let mut buf = [0u8; 65536];
            while got_a.len() < want.0 || got_b.len() < want.1 {
                let n = std::io::Read::read(&mut stdout, &mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                for l in parser.feed(&buf[..n]) {
                    match l.key.as_str() {
                        "ka" => got_a.extend(l.bytes),
                        _ => got_b.extend(l.bytes),
                    }
                }
            }
            (got_a, got_b, parser.offset("ka"), parser.offset("kb"))
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while !reader.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        // Ends the reader too if lines went missing and it is still waiting.
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .status();
        let _ = child.wait();
        let (got_a, got_b, ka, kb) = reader.join().expect("join");
        let _ = std::fs::remove_dir_all(&home);
        assert!(got_a == long.as_bytes(), "the long lines came apart");
        assert!(got_b == short.as_bytes(), "the short lines came apart");
        assert_eq!(ka, Some(long.len() as u64));
        assert_eq!(kb, Some(short.len() as u64));
    }

    #[test]
    fn vibe_launch_auto_selects_file_token_store_when_present() {
        let dir = SessionDir::new("s1").unwrap();
        let spec = crate::harness::Harness::Vibe.launch(None);
        let script = dir.launch_script(&spec, "/tmp");
        assert!(
            script.contains(r#"[ -z "${VIBE_TOKEN_STORE:-}" ] && [ -f "${VIBE_HOME:-$HOME/.vibe}"/oidc_tokens.json ] && export VIBE_TOKEN_STORE=file"#),
            "{script}"
        );

        let mut profile_spec = crate::harness::Harness::Vibe.launch(None);
        profile_spec
            .env
            .push(("VIBE_HOME".into(), "~/.acc/accounts/vibe/work".into()));
        let profile_script = dir.launch_script(&profile_spec, "/tmp");
        assert!(
            profile_script.contains("oidc_tokens.json ] && export VIBE_TOKEN_STORE=file"),
            "{profile_script}"
        );
        assert!(
            profile_script.contains(r#""$HOME"/.acc/accounts/vibe/work/oidc_tokens.json"#),
            "{profile_script}"
        );
    }
}
