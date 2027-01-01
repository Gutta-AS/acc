//! Snapshots of a session's working tree at the edges of each turn, so a
//! client can show what one turn changed on disk and put the files back.
//!
//! A snapshot is a commit of everything git wouldn't ignore, made with a
//! temporary index: the user's index, stash, branch and files are never
//! touched. It is kept under `refs/acc/cp/<session>/<seq>` (never pushed or
//! fetched by default) and described by one line of `checkpoints.ndjson` in
//! the session directory ([`Checkpoint`]). Two writers cover every turn:
//!
//! - [`follower_script`], started with the harness, reads each protocol's
//!   own turn markers from the log, so it also sees turns no client sent.
//! - [`create_script`], run by [`crate::session::Session::input_exec`]
//!   before a prompt is written. It is exact, and the only start ACP turns
//!   have: their prompts never appear in the log.
//!
//! Outside a git work tree everything here does nothing. Only `git` and
//! POSIX tools (with `xargs -0`) are used.

use serde::{Deserialize, Serialize};

use crate::detached::{RUNNING, SessionDir, quote_path};
use crate::harness::Harness;
use crate::shell::quote;

/// Marks (and their refs) kept per session.
pub const KEEP: u32 = 200;
/// Untracked files larger than this many bytes are left out.
pub const MAX_UNTRACKED: u64 = 5 * 1024 * 1024;

/// Exit code when there is no such checkpoint (or it was pruned).
pub const EXIT_NO_CHECKPOINT: u32 = 10;
/// Exit code of [`restore_script`] while a turn is running.
pub const EXIT_BUSY: u32 = 11;
/// Exit code of [`restore_script`] when git refused to update the files.
/// Nothing was changed.
pub const EXIT_RESTORE: u32 = 12;

/// Why a checkpoint was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckpointKind {
    /// The follower started, before the first prompt.
    Baseline,
    /// A turn starts.
    Start,
    /// A turn ended, however it ended.
    End,
    /// What a rewind is about to replace. Restoring it undoes the rewind.
    PreRewind,
    /// The files as a rewind left them.
    Rewind,
}

impl CheckpointKind {
    fn name(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Start => "start",
            Self::End => "end",
            Self::PreRewind => "pre-rewind",
            Self::Rewind => "rewind",
        }
    }
}

/// Who took a checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointSource {
    /// Before a client's prompt was written: exact.
    Input,
    /// The follower, on a marker in the log: taken just after it.
    Log,
    /// A rewind.
    Rewind,
}

/// One line of `checkpoints.ndjson`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Counts up from 1 for the session's life.
    pub seq: u32,
    pub kind: CheckpointKind,
    pub source: CheckpointSource,
    /// By the host's clock, in whole seconds.
    pub at_ms: u64,
    /// The session log's length at the marker (for `input`, when the prompt
    /// was about to be written). Compare with
    /// [`crate::transcript::Item::log_offset`].
    pub log_offset: u64,
    pub commit: String,
    pub tree: String,
    /// The branch's commit then; empty before the first one.
    pub head: String,
    /// Untracked files left out for their size.
    pub skipped: u32,
}

/// What a rewind did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreSummary {
    /// Files changed, brought back and removed by the rewind.
    pub changed: u32,
    pub created: u32,
    pub deleted: u32,
    /// Restore this checkpoint to undo it.
    pub pre_rewind: u32,
    /// The branch is on another commit than it was at the checkpoint. Only
    /// files are rewound.
    pub head_moved: bool,
    /// Commits on the branch since the checkpoint.
    pub commits_since: u32,
}

/// Shell functions shared by the scripts. They want `$d` (session
/// directory), `$sid` and `$cwd`.
///
/// `acc_tree` leaves the working tree's git tree in `$tree` and its index
/// (with fresh stat data) in `$GIT_INDEX_FILE`, having moved to the top of
/// the repository. It starts from a copy of the user's index, so unchanged
/// files aren't hashed again; `cp -p` keeps the timestamp git's racy-file
/// check compares with.
fn lib(dir: &SessionDir, cwd: &str) -> String {
    format!(
        r#"d={d}
sid={sid}
cwd={cwd}
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
acc_f="$d/checkpoints.ndjson"
acc_git() {{ git -c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.splitIndex=false -c core.quotePath=false "$@"; }}
acc_clean() {{ rm -f "$acc_i" "$acc_i.lock" "$acc_i.big"; [ -z "$acc_l" ] || rm -rf "$d/cp.lock"; }}
acc_begin() {{
[ -d "$d" ] && cd "$cwd" 2>/dev/null && acc_top=$(git rev-parse --show-toplevel 2>/dev/null) && [ -n "$acc_top" ] && cd "$acc_top" || return 1
acc_l=; acc_i="$d/cp.index.$$"
trap acc_clean EXIT
trap 'exit 1' HUP INT TERM
}}
acc_lock() {{
n=0
until mkdir "$d/cp.lock" 2>/dev/null; do
[ -d "$d" ] || return 1
h=$(cat "$d/cp.lock/pid" 2>/dev/null)
if [ -n "$h" ] && ! kill -0 "$h" 2>/dev/null || [ -n "$(find "$d/cp.lock" -prune -mmin +10 2>/dev/null)" ]; then rm -rf "$d/cp.lock"; fi
n=$((n + 1)); [ "$n" -lt 600 ] || return 1
sleep 0.05
done
acc_l=1; echo $$ >"$d/cp.lock/pid"
}}
acc_tree() {{
rm -f "$acc_i"
real=$(git rev-parse --git-path index)
[ ! -f "$real" ] || cp -p "$real" "$acc_i" || return 1
GIT_INDEX_FILE="$acc_i"; export GIT_INDEX_FILE
head=$(git rev-parse -q --verify HEAD) || head=
acc_git ls-files -z -o --exclude-standard | xargs -0 sh -c 'for f do set -- "$@" "./$f"; shift; done; [ $# -eq 0 ] || find "$@" -prune -type f -size +{MAX_UNTRACKED}c' acc-big >"$acc_i.big"
skipped=$(wc -l <"$acc_i.big" | tr -d ' ')
if [ "$skipped" = 0 ]; then
acc_git add -A --ignore-errors >/dev/null 2>&1
else
{{ echo ':(top)'; sed 's|^\./|:(top,literal,exclude)|' "$acc_i.big"; }} | acc_git add -A --ignore-errors --pathspec-from-file=- >/dev/null 2>&1
fi
tree=$(acc_git write-tree 2>/dev/null) && [ -n "$tree" ]
}}
acc_field() {{ tail -n 1 "$acc_f" 2>/dev/null | sed -n 's/.*"'"$1"'":"\{{0,1\}}\([^",}}]*\).*/\1/p'; }}
acc_mark() {{
seq=$(acc_field seq); seq=$((${{seq:-0}} + 1))
commit=
[ "$(acc_field tree)" != "$tree" ] || commit=$(acc_field commit)
if [ -z "$commit" ]; then
commit=$(GIT_AUTHOR_NAME=ACC GIT_AUTHOR_EMAIL=acc@localhost GIT_COMMITTER_NAME=ACC GIT_COMMITTER_EMAIL=acc@localhost acc_git commit-tree "$tree" ${{head:+-p "$head"}} -m "acc checkpoint $sid $seq $1") || return 1
fi
acc_git update-ref "refs/acc/cp/$sid/$seq" "$commit" || return 1
printf '{{"seq":%d,"kind":"%s","source":"%s","at_ms":%s000,"log_offset":%d,"commit":"%s","tree":"%s","head":"%s","skipped":%d}}\n' "$seq" "$1" "$2" "$(date +%s)" "${{3:-$(wc -c <"$d/out.ndjson" | tr -d ' ')}}" "$commit" "$tree" "$head" "$skipped" >>"$acc_f"
if [ "$seq" -gt {KEEP} ]; then acc_prune {KEEP}; fi
}}
acc_prune() {{
last=$(acc_field seq)
acc_git for-each-ref --format='%(refname)' "refs/acc/cp/$sid/" | awk -F/ -v n="$((${{last:-0}} - $1))" -v k="$1" 'k == 0 || $NF + 0 <= n {{ print "delete " $0 }}' | acc_git update-ref --stdin
tail -n "$1" "$acc_f" >"$acc_f.new" 2>/dev/null && mv -f "$acc_f.new" "$acc_f"
}}
"#,
        d = dir.dir_expr(),
        sid = dir.id(),
        cwd = quote_path(cwd),
    )
}

/// One checkpoint, as a subshell that never fails or reads stdin. `offset`
/// is a shell word, empty for the log's current length.
fn create(kind: &str, source: &str, offset: &str) -> String {
    format!(
        "( acc_begin && acc_lock && acc_tree && acc_mark {kind} {source} {offset} ) </dev/null >/dev/null 2>&1 || true\n"
    )
}

/// Script that takes one checkpoint of the working tree around `cwd`.
/// Prints nothing and always succeeds, so it can run before a write.
pub fn create_script(dir: &SessionDir, cwd: &str, kind: CheckpointKind) -> String {
    // All in one subshell: nothing leaks into a script that follows.
    format!(
        "(\n{}{})\n",
        lib(dir, cwd),
        create(kind.name(), "input", "").trim_end_matches('\n').to_owned() + "\n"
    )
}

/// Script printing `checkpoints.ndjson`, for [`parse_checkpoints`].
pub fn list_script(dir: &SessionDir) -> String {
    format!("cat {}/checkpoints.ndjson 2>/dev/null\ntrue\n", dir.dir_expr())
}

/// Script printing what changed between two checkpoints (or since `from`
/// when `to` is `None`) as a `git diff` for [`crate::item::parse_unified`],
/// with paths from the top of the repository.
pub fn diff_script(dir: &SessionDir, cwd: &str, from: u32, to: Option<u32>) -> String {
    let to = match to {
        Some(to) => format!(
            "b=$(git rev-parse -q --verify \"refs/acc/cp/$sid/{to}^{{tree}}\") || exit {EXIT_NO_CHECKPOINT}\n"
        ),
        None => "acc_tree || exit 1\nb=$tree\n".to_owned(),
    };
    format!(
        "{}acc_begin || exit {EXIT_NO_CHECKPOINT}\n\
         a=$(git rev-parse -q --verify \"refs/acc/cp/$sid/{from}^{{tree}}\") || exit {EXIT_NO_CHECKPOINT}\n\
         {to}\
         acc_git diff --no-color --no-ext-diff -M \"$a\" \"$b\" --\n",
        lib(dir, cwd),
    )
}

/// Script that puts the files back to checkpoint `seq` and prints a
/// [`RestoreSummary`]. What is there now is kept as a `pre-rewind`
/// checkpoint first. Files only: the branch, its commits and the index stay,
/// and so do ignored files. Refuses with [`EXIT_BUSY`] while the follower
/// sees a turn running, and changes nothing on any failure.
pub fn restore_script(dir: &SessionDir, cwd: &str, seq: u32) -> String {
    format!(
        "{}{RUNNING}acc_begin || exit {EXIT_NO_CHECKPOINT}\n\
         acc_lock || {{ echo 'acc: checkpoints are busy' >&2; exit {EXIT_BUSY}; }}\n\
         if [ \"$(acc_field kind)\" = start ] && [ \"$(acc_field source)\" = log ] && acc_running; then echo 'acc: a turn is running' >&2; exit {EXIT_BUSY}; fi\n\
         target=$(git rev-parse -q --verify \"refs/acc/cp/$sid/{seq}^{{tree}}\") || {{ echo 'acc: no such checkpoint' >&2; exit {EXIT_NO_CHECKPOINT}; }}\n\
         then=$(sed -n 's/^{{\"seq\":{seq},.*\"head\":\"\\([0-9a-f]*\\)\".*/\\1/p' \"$acc_f\")\n\
         acc_tree || exit 1\n\
         # Files the target has and this snapshot left out (ignored or too\n\
         # big since) would be overwritten: keep them in pre-rewind too.\n\
         acc_git diff-tree -r -z --name-only --no-renames --diff-filter=A \"$tree\" \"$target\" | \
         xargs -0 sh -c 'for f do if [ -f \"$f\" ] || [ -L \"$f\" ]; then printf \"%s\\\\0\" \"$f\"; fi; done' acc-keep >\"$acc_i.big\"\n\
         if [ -s \"$acc_i.big\" ]; then\n\
         GIT_LITERAL_PATHSPECS=1 acc_git add -f --pathspec-from-file=\"$acc_i.big\" --pathspec-file-nul >&2 || exit 1\n\
         tree=$(acc_git write-tree) || exit 1\n\
         fi\n\
         acc_mark pre-rewind rewind || exit 1\n\
         pre=$seq; cur=$tree\n\
         acc_git read-tree -m -u \"$cur\" \"$target\" >&2 || exit {EXIT_RESTORE}\n\
         tree=$target\n\
         acc_mark rewind rewind || exit 1\n\
         since=0; moved=false\n\
         if [ \"$then\" != \"$head\" ]; then moved=true; since=$(git rev-list --count ${{then:+\"^$then\"}} \"$head\" 2>/dev/null) || since=0; fi\n\
         acc_git diff-tree -r --name-status --no-renames \"$cur\" \"$target\" | awk -v pre=\"$pre\" -v moved=\"$moved\" -v since=\"${{since:-0}}\" '\
         /^A/ {{ a++ }} /^D/ {{ d++ }} /^[MT]/ {{ m++ }} \
         END {{ printf \"{{\\\"changed\\\":%d,\\\"created\\\":%d,\\\"deleted\\\":%d,\\\"pre_rewind\\\":%d,\\\"head_moved\\\":%s,\\\"commits_since\\\":%d}}\\n\", m, a, d, pre, moved, since }}'\n",
        lib(dir, cwd),
    )
}

/// Script that keeps the session's last `keep` checkpoints; 0 removes them
/// all. `git gc` reclaims the objects later.
pub fn prune_script(dir: &SessionDir, cwd: &str, keep: u32) -> String {
    format!(
        "(\n{}acc_begin && acc_lock && acc_prune {keep}\n) </dev/null >/dev/null 2>&1 || true\n",
        lib(dir, cwd)
    )
}

/// Tells the follower to stop without another checkpoint; run it before
/// deleting a session.
pub fn unfollow_script(dir: &SessionDir) -> String {
    format!("[ ! -d {d} ] || echo stop >{d}/cp.run\n", d = dir.dir_expr())
}

/// Prints `start <offset>` and `end <offset>` for the log's turn edges.
/// Markers mid-turn (Claude says `running` again after an approval) and
/// those of subagents' own turns are not edges.
const PROGRAM: &str = r#"
function field(k,   m) {
  if (match($0, "\"" k "\": *\"[^\"\\\\]*\"")) {
    m = substr($0, RSTART, RLENGTH)
    sub(/^"[^"]*": *"/, "", m); sub(/"$/, "", m)
    return m
  }
  return ""
}
function root(   r) { r = field("rootTurnId"); return r == "" || r == field("id") }
{
  off += length($0) + 1
  e = ""
  if (h == "claude") {
    if ($0 ~ /"subtype": *"session_state_changed"/ && $0 ~ /"state": *"running"/) e = "start"
    else if ($0 ~ /"type": *"result"/) e = "end"
  } else if (h == "codex") {
    if ($0 ~ /"method": *"turn\/started"/) { if (root()) e = "start" }
    else if ($0 ~ /"method": *"turn\/completed"/) { if (root()) e = "end" }
  } else if (h == "pi") {
    if ($0 ~ /"type": *"agent_start"/) e = "start"
    else if ($0 ~ /"type": *"agent_settled"/) e = "end"
  } else if ($0 ~ /"stopReason": *"/ && $0 !~ /"method":/) e = "end"
  if (e == "start" && open) e = ""
  if (e == "start") open = 1
  if (e == "end") open = 0
  if (e != "") { print e, off; fflush() }
}
"#;

/// Starts the follower: run it right after a launch script, in the same
/// shell. It takes the baseline, then a checkpoint at every turn edge in
/// the log, and ends with the harness (closing a turn it cut short).
/// A later launch of the same session replaces it.
pub fn follower_script(dir: &SessionDir, cwd: &str, harness: Harness) -> String {
    let body = format!(
        "{lib}\
         echo $$ >\"$d/cp.run\"\n\
         pid=$(cat \"$d/pid\")\n\
         LC_ALL=C; export LC_ALL\n\
         {baseline}\
         # mawk would hold lines back until its buffer fills.\n\
         case \"$(awk -W version </dev/null 2>&1 | head -n 1)\" in mawk*) w='-W interactive';; *) w=;; esac\n\
         {{ tail -c \"+$(($1 + 1))\" -f \"$d/out.ndjson\" & echo $! >\"$d/cp.tail.$$\"; wait; }} \
         | awk $w -v h={harness} -v off=\"$1\" {program} \
         | while read -r kind off; do\n{snap}done &\n\
         w=$!\n\
         while kill -0 \"$pid\" 2>/dev/null && [ ! -f \"$d/exit\" ] && [ \"$(cat \"$d/cp.run\" 2>/dev/null)\" = $$ ]; do sleep 1; done\n\
         sleep 1\n\
         kill \"$(cat \"$d/cp.tail.$$\")\" 2>/dev/null\n\
         wait $w\n\
         rm -f \"$d/cp.tail.$$\"\n\
         if [ \"$(cat \"$d/cp.run\" 2>/dev/null)\" = $$ ]; then\n\
         if [ \"$(acc_field kind)\" = start ]; then\n{end}fi\n\
         rm -f \"$d/cp.run\"\n\
         fi\n",
        lib = lib(dir, cwd),
        baseline = create("baseline", "log", "\"$1\""),
        snap = create("\"$kind\"", "log", "\"$off\""),
        end = create("end", "log", ""),
        harness = match harness {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Pi => "pi",
            Harness::Cursor | Harness::Copilot | Harness::Opencode | Harness::Antigravity | Harness::Vibe => {
                "acp"
            }
        },
        program = quote(PROGRAM),
    );
    // `$acc_l` is the log's length before this run (the launch script's).
    format!(
        "nohup sh -c {} acc-checkpoints \"$acc_l\" </dev/null >/dev/null 2>&1 &\n",
        quote(&body)
    )
}

/// Parses `checkpoints.ndjson`, skipping lines it can't read.
pub fn parse_checkpoints(text: &str) -> Vec<Checkpoint> {
    text.lines()
        .filter_map(|l| serde_json::from_str(l.trim()).ok())
        .collect()
}

/// Parses [`restore_script`]'s output.
pub fn parse_restore(text: &str) -> Option<RestoreSummary> {
    text.lines()
        .rev()
        .find_map(|l| serde_json::from_str(l.trim()).ok())
}

/// The scripts against a real `git`.
#[cfg(all(test, unix))]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::detached::ROOT;
    use crate::harness::{LaunchSpec, Protocol};
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn sh(home: &Path, script: &str) -> (String, Option<i32>) {
        let out = Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::null())
            .output()
            .expect("sh");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            out.status.code(),
        )
    }

    struct Fix {
        home: PathBuf,
        repo: PathBuf,
        dir: SessionDir,
    }

    impl Drop for Fix {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    impl Fix {
        fn new(tag: &str) -> Self {
            let home = std::env::temp_dir().join(format!("acc-cp-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(home.join("my proj/sub")).unwrap();
            let home = home.canonicalize().unwrap();
            let f = Self {
                repo: home.join("my proj"),
                dir: SessionDir::new("s1").unwrap(),
                home,
            };
            std::fs::create_dir_all(f.session()).unwrap();
            std::fs::write(f.session().join("out.ndjson"), "").unwrap();
            f.write("a.txt", "one\n");
            f.write("sub/b.txt", "keep\n");
            f.write(".gitignore", "build/\n");
            f.git("init -q -b main && git add -A && git -c user.name=t -c user.email=t@t commit -q -m init");
            f
        }
        fn session(&self) -> PathBuf {
            self.home.join(ROOT).join("s1")
        }
        fn write(&self, p: &str, s: &str) {
            let p = self.repo.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        }
        fn read(&self, p: &str) -> Option<String> {
            std::fs::read_to_string(self.repo.join(p)).ok()
        }
        fn git(&self, args: &str) -> String {
            let (out, code) = sh(
                &self.home,
                &format!("cd {} && git {args}", quote(&self.repo.to_string_lossy())),
            );
            assert_eq!(code, Some(0), "git {args}");
            out
        }
        fn cwd(&self) -> String {
            self.repo.join("sub").to_string_lossy().into_owned()
        }
        fn create(&self, kind: CheckpointKind) -> u32 {
            let (out, code) = sh(&self.home, &create_script(&self.dir, &self.cwd(), kind));
            assert_eq!((out.as_str(), code), ("", Some(0)));
            self.list().last().expect("a checkpoint").seq
        }
        fn list(&self) -> Vec<Checkpoint> {
            parse_checkpoints(&sh(&self.home, &list_script(&self.dir)).0)
        }
        fn restore(&self, seq: u32) -> (Option<RestoreSummary>, Option<i32>) {
            let (out, code) = sh(&self.home, &restore_script(&self.dir, &self.cwd(), seq));
            (parse_restore(&out), code)
        }
        fn diff(&self, from: u32, to: Option<u32>) -> Vec<String> {
            let (out, code) = sh(&self.home, &diff_script(&self.dir, &self.cwd(), from, to));
            assert_eq!(code, Some(0));
            let mut paths: Vec<_> = out
                .lines()
                .filter_map(|l| l.strip_prefix("diff --git a/"))
                .map(|l| l.split(" b/").next().unwrap().to_owned())
                .collect();
            paths.sort();
            paths
        }
        fn refs(&self) -> usize {
            self.git("for-each-ref refs/acc/cp/").lines().count()
        }
    }

    #[test]
    fn snapshots_diff_rewind_and_undo() {
        let f = Fix::new("flow");
        // The user has something staged; it must stay exactly so.
        f.write("a.txt", "staged\n");
        f.git("add a.txt");
        f.write("a.txt", "one\nuser\n");
        f.write("build/out.o", "v1");
        f.write("untracked [x] 'q'.txt", "mine\n");
        let index = f.git("ls-files -s");
        let s1 = f.create(CheckpointKind::Start);

        f.write("a.txt", "agent\n");
        f.write("new/deep.txt", "new\n");
        f.write("untracked [x] 'q'.txt", "changed\n");
        std::fs::remove_file(f.repo.join("sub/b.txt")).unwrap();
        f.write("build/out.o", "v2");
        assert_eq!(f.diff(s1, None).len(), 4, "a running turn diffs to now");
        let e1 = f.create(CheckpointKind::End);
        f.write("later.txt", "user\n");
        assert_eq!(
            f.diff(s1, Some(e1)),
            ["a.txt", "new/deep.txt", "sub/b.txt", "untracked [x] 'q'.txt"]
        );

        let (sum, code) = f.restore(s1);
        assert_eq!(code, Some(0));
        let sum = sum.unwrap();
        assert_eq!((sum.changed, sum.created, sum.deleted), (2, 1, 2), "{sum:?}");
        assert!(!sum.head_moved);
        assert_eq!(f.read("a.txt").as_deref(), Some("one\nuser\n"));
        assert_eq!(f.read("sub/b.txt").as_deref(), Some("keep\n"));
        assert_eq!(f.read("untracked [x] 'q'.txt").as_deref(), Some("mine\n"));
        assert!(!f.repo.join("new").exists() && f.read("later.txt").is_none());
        assert_eq!(f.read("build/out.o").as_deref(), Some("v2"), "ignored files stay");
        assert_eq!(f.git("ls-files -s"), index, "the user's index is untouched");
        assert_eq!(f.git("stash list"), "");

        let (undo, code) = f.restore(sum.pre_rewind);
        assert_eq!(code, Some(0));
        assert_eq!(undo.unwrap().created, 2);
        assert_eq!(f.read("later.txt").as_deref(), Some("user\n"));
        assert_eq!(f.read("a.txt").as_deref(), Some("agent\n"));
        assert!(f.read("sub/b.txt").is_none());
        let left: Vec<_> = std::fs::read_dir(f.session())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("cp."))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(f.restore(99).1, Some(EXIT_NO_CHECKPOINT as i32));
    }

    #[test]
    fn same_tree_reuses_the_commit_and_big_files_are_left_out() {
        let f = Fix::new("dedupe");
        f.create(CheckpointKind::Baseline);
        f.create(CheckpointKind::Start);
        let l = f.list();
        assert_eq!(l[0].commit, l[1].commit);
        assert_eq!(
            (l[0].kind, l[1].kind, l[1].seq),
            (CheckpointKind::Baseline, CheckpointKind::Start, 2)
        );
        assert_eq!(f.refs(), 2, "each mark holds its commit");

        std::fs::write(f.repo.join("dump [1].bin"), vec![0u8; MAX_UNTRACKED as usize + 1]).unwrap();
        f.write("small.txt", "s\n");
        f.create(CheckpointKind::End);
        assert_eq!(f.list()[2].skipped, 1);
        assert_eq!(f.diff(2, Some(3)), ["small.txt"]);
        assert_eq!(f.restore(1).1, Some(0));
        assert!(f.read("small.txt").is_none());
        assert!(f.repo.join("dump [1].bin").exists(), "left out, so left alone");
    }

    #[test]
    fn files_ignored_since_are_kept_for_undo() {
        let f = Fix::new("ignored");
        f.write("gen/x.txt", "before\n");
        let s = f.create(CheckpointKind::Start);
        f.write(".gitignore", "build/\ngen/\n");
        f.write("gen/x.txt", "after\n");
        let (sum, code) = f.restore(s);
        assert_eq!(code, Some(0));
        assert_eq!(f.read("gen/x.txt").as_deref(), Some("before\n"));
        assert_eq!(f.restore(sum.unwrap().pre_rewind).1, Some(0));
        assert_eq!(f.read("gen/x.txt").as_deref(), Some("after\n"));
    }

    #[test]
    fn a_moved_head_is_reported_and_kept() {
        let f = Fix::new("head");
        let s = f.create(CheckpointKind::Start);
        f.write("a.txt", "agent\n");
        f.git("-c user.name=t -c user.email=t@t commit -q -am agent");
        let head = f.git("rev-parse HEAD");
        let (sum, _) = f.restore(s);
        let sum = sum.unwrap();
        assert_eq!((sum.head_moved, sum.commits_since), (true, 1));
        assert_eq!(f.git("rev-parse HEAD"), head);
        assert_eq!(f.read("a.txt").as_deref(), Some("one\n"));
    }

    #[test]
    fn prunes_and_ignores_directories_outside_git() {
        let f = Fix::new("prune");
        for i in 0..4 {
            f.write("a.txt", &format!("{i}\n"));
            f.create(CheckpointKind::End);
        }
        sh(&f.home, &prune_script(&f.dir, &f.cwd(), 2));
        assert_eq!(f.list().iter().map(|c| c.seq).collect::<Vec<_>>(), [3, 4]);
        assert_eq!(f.refs(), 2);
        sh(&f.home, &prune_script(&f.dir, &f.cwd(), 0));
        assert_eq!((f.list().len(), f.refs()), (0, 0));

        let plain = f.home.to_string_lossy().into_owned();
        let s = create_script(&f.dir, &plain, CheckpointKind::Start);
        assert_eq!(sh(&f.home, &s), (String::new(), Some(0)));
        assert!(f.list().is_empty());
    }

    #[test]
    fn an_unborn_branch_works() {
        let f = Fix::new("unborn");
        std::fs::remove_dir_all(f.repo.join(".git")).unwrap();
        f.git("init -q -b main");
        let s = f.create(CheckpointKind::Start);
        assert_eq!(f.list()[0].head, "");
        f.write("a.txt", "agent\n");
        assert_eq!(f.restore(s).1, Some(0));
        assert_eq!(f.read("a.txt").as_deref(), Some("one\n"));
    }

    fn wait_for(f: &Fix, what: impl Fn(&[Checkpoint]) -> bool) -> Vec<Checkpoint> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let l = f.list();
            if what(&l) || Instant::now() > deadline {
                return l;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `cat` as the harness, with the follower started by the launch.
    fn launch(f: &Fix, harness: Harness) {
        let spec = LaunchSpec {
            program: "cat".into(),
            args: vec![],
            env: vec![],
            protocol: Protocol::Acp,
            sandbox: None,
        };
        let (_, code) = sh(
            &f.home,
            &format!(
                "{}{}",
                f.dir.launch_script(&spec, &f.cwd()),
                follower_script(&f.dir, &f.cwd(), harness)
            ),
        );
        assert_eq!(code, Some(0));
        wait_for(f, |l| l.iter().any(|c| c.kind == CheckpointKind::Baseline));
    }

    fn feed(f: &Fix, log: &str) {
        let mut p = Command::new("sh")
            .arg("-c")
            .arg(f.dir.input_script())
            .env("HOME", &f.home)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        p.stdin.take().unwrap().write_all(log.as_bytes()).unwrap();
        p.wait().unwrap();
    }

    fn kinds(l: &[Checkpoint]) -> Vec<CheckpointKind> {
        l.iter().map(|c| c.kind).collect()
    }

    #[test]
    fn the_follower_marks_every_harness_turn() {
        use CheckpointKind::{Baseline, End, Start};
        for (tag, harness, log, want) in [
            (
                "claude",
                Harness::Claude,
                include_str!("../tests/fixtures/claude/permission-deny.ndjson"),
                vec![Baseline, Start, End],
            ),
            (
                "codex",
                Harness::Codex,
                include_str!("../tests/fixtures/codex/subagent-0.162.1.ndjson"),
                vec![Baseline, Start, End],
            ),
            (
                "pi",
                Harness::Pi,
                include_str!("../tests/fixtures/pi/rpc-turn-with-dialog.jsonl"),
                vec![Baseline, Start, End],
            ),
            (
                "cursor",
                Harness::Cursor,
                include_str!("../tests/fixtures/acp/cursor-2026.10.01.out.ndjson"),
                vec![Baseline, End],
            ),
        ] {
            let f = Fix::new(tag);
            launch(&f, harness);
            feed(&f, log);
            let l = wait_for(&f, |l| l.len() >= want.len());
            assert_eq!(kinds(&l), want, "{tag}");
            assert!(l.iter().all(|c| c.source == CheckpointSource::Log));
            let end = l.last().unwrap().log_offset as usize;
            assert!(end <= log.len() && log.as_bytes()[end - 1] == b'\n', "{tag}");
            sh(&f.home, &f.dir.stop_script());
        }
    }

    #[test]
    fn a_checkpoint_before_a_write_leaves_the_bytes_alone() {
        let f = Fix::new("input");
        launch(&f, Harness::Cursor);
        let mut p = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "{}{}",
                create_script(&f.dir, &f.cwd(), CheckpointKind::Start),
                f.dir.input_script()
            ))
            .env("HOME", &f.home)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        p.stdin.take().unwrap().write_all(b"hello\n").unwrap();
        assert!(p.wait().unwrap().success());
        let deadline = Instant::now() + Duration::from_secs(5);
        let log = f.session().join("out.ndjson");
        while std::fs::read(&log).unwrap() != b"hello\n" && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(std::fs::read(&log).unwrap(), b"hello\n");
        let l = f.list();
        assert_eq!(kinds(&l), [CheckpointKind::Baseline, CheckpointKind::Start]);
        assert_eq!((l[1].source, l[1].log_offset), (CheckpointSource::Input, 0));
        sh(&f.home, &f.dir.stop_script());
    }

    #[test]
    fn an_exit_closes_the_turn_and_a_running_turn_refuses_rewind() {
        let f = Fix::new("exit");
        launch(&f, Harness::Pi);
        feed(&f, "{\"type\":\"agent_start\"}\n");
        wait_for(&f, |l| l.len() == 2);
        assert_eq!(f.restore(1).1, Some(EXIT_BUSY as i32));
        f.write("a.txt", "partial\n");
        sh(&f.home, &f.dir.stop_script());
        let l = wait_for(&f, |l| l.len() == 3);
        assert_eq!(l.last().unwrap().kind, CheckpointKind::End);
        assert_eq!(f.diff(2, Some(3)), ["a.txt"]);

        // Relaunched, the numbers go on.
        launch(&f, Harness::Pi);
        let l = wait_for(&f, |l| l.len() == 4);
        assert_eq!((l[3].seq, l[3].kind), (4, CheckpointKind::Baseline));
        sh(&f.home, &unfollow_script(&f.dir));
        sh(&f.home, &f.dir.kill_script(2_000));
    }
}
