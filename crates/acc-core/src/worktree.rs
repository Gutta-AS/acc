//! A git worktree per session, so several agents can work on one repository
//! at once without touching each other's files or the user's checkout.
//!
//! [`add_script`] makes the worktree before launch and prints the directory
//! to launch in (absolute, as ACP harnesses need); the session's
//! [`crate::session::LaunchRequest::worktree`] names it. The session then
//! hands out [`diff_script`] (what the agent changed: a `git diff` for
//! [`crate::item::parse_unified`]), [`merge_script`] and [`discard_script`].
//!
//! Layout under `$HOME/.acc/w/`: `<name>/` is the worktree, on branch
//! `acc/<name>` (or the one given to [`add_script_with`]), and `<name>.meta` holds three lines: the commit the
//! session's changes are counted from, the repository's top level and the
//! branch. Only `git` and POSIX tools are used.

use crate::shell::quote;

/// Root directory for worktrees, relative to `$HOME`.
pub const ROOT: &str = ".acc/w";

/// Exit code of [`add_script`] when the directory isn't in a git
/// repository, or the base isn't a commit.
pub const EXIT_NO_REPO: u32 = 6;
/// Exit code of [`merge_script`] when the merge conflicts. Nothing was
/// merged; the session's own commit stays on its branch.
pub const EXIT_CONFLICT: u32 = 7;
/// Exit code of [`diff_script`], [`merge_script`] and [`discard_script`]
/// when there is no such worktree.
pub const EXIT_NO_WORKTREE: u32 = 9;

/// Whether `name` can name a worktree: `[A-Za-z0-9_-]{1,64}`, like
/// session ids.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The branch a worktree's changes are on.
pub fn branch(name: &str) -> String {
    format!("acc/{name}")
}

fn paths(name: &str) -> String {
    format!(
        "wt=\"$HOME\"/{ROOT}/{name}\n\
         m=\"$wt.meta\"\n"
    )
}

const NEED_META: &str = concat!(
    "[ -f \"$m\" ] || { echo 'acc: no such worktree' >&2; exit ",
    9,
    "; }\n"
);
const _: () = assert!(EXIT_NO_WORKTREE == 9);

/// Commits without failing on a host whose git has no identity configured.
const IDENTITY: &str =
    "git config user.email >/dev/null 2>&1 && id= || id='-c user.name=ACC -c user.email=acc@localhost'\n";

/// Script that makes worktree `name` for the repository `cwd` is in,
/// starting at `base` (a commit-ish; `HEAD` when `None`), and prints the
/// directory matching `cwd` inside it. A worktree that already exists is
/// reused, so relaunching a session lands in the same files. Exits
/// [`EXIT_NO_REPO`] when `cwd` isn't in a repository. `name` must pass
/// [`valid_name`].
pub fn add_script(cwd: &str, name: &str, base: Option<&str>) -> String {
    add(cwd, name, Some(base.unwrap_or("HEAD")), None, false, false)
}

/// [`add_script`] with more say: the worktree starts at `base` (a
/// commit-ish such as `origin/main`; when `None`, the default branch of
/// the repository's remote, `origin` if it has one, else `HEAD` when it has
/// no remote) on branch `branch` (`acc/<name>` when `None`; an existing
/// branch is checked out as it is). With `fetch` the remote is fetched
/// first, so the base is the remote's latest. The branch is recorded in
/// `<name>.meta`. Prints two lines: the directory matching `cwd` in the
/// worktree, then its branch (read back from `.meta` for a worktree that
/// already existed). Exits [`EXIT_NO_REPO`] when `cwd` isn't in a
/// repository or the base isn't a commit, and [`EXIT_BAD_BRANCH`] for a
/// branch name git refuses.
pub fn add_script_with(
    cwd: &str,
    name: &str,
    base: Option<&str>,
    branch: Option<&str>,
    fetch: bool,
) -> String {
    add(cwd, name, base, branch, fetch, true)
}

/// Exit code of [`add_script_with`] when git refuses the branch name, or
/// the remote can't be fetched or has no default branch to start from.
pub const EXIT_BAD_BRANCH: u32 = 8;

/// The remote to fetch and take the default branch of: `origin`, else the
/// first one; empty when there is none.
const REMOTE: &str = "r=$(git remote | grep -x origin || git remote | head -n 1)\n";

fn add(
    cwd: &str,
    name: &str,
    base: Option<&str>,
    branch: Option<&str>,
    fetch: bool,
    report_branch: bool,
) -> String {
    let default_branch = self::branch(name);
    let br = quote(branch.unwrap_or(&default_branch));
    let fetch = if fetch {
        format!(
            "if [ -n \"$r\" ]; then git fetch -q \"$r\" >&2 || {{ echo \"acc: can't fetch $r\" >&2; exit {EXIT_BAD_BRANCH}; }}; \
             git rev-parse -q --verify \"refs/remotes/$r/HEAD\" >/dev/null || git remote set-head \"$r\" --auto >/dev/null 2>&1; fi\n"
        )
    } else {
        String::new()
    };
    let base = match base {
        Some(b) => format!(
            "base=$(git rev-parse -q --verify {})",
            quote(&format!("{b}^{{commit}}"))
        ),
        None => format!(
            "if [ -n \"$r\" ]; then \
             git rev-parse -q --verify \"refs/remotes/$r/HEAD\" >/dev/null || \
             {{ echo \"acc: can't tell $r's default branch; fetch, or pass a base\" >&2; exit {EXIT_BAD_BRANCH}; }}; \
             base=$(git rev-parse -q --verify \"refs/remotes/$r/HEAD^{{commit}}\"); \
             else base=$(git rev-parse -q --verify 'HEAD^{{commit}}'); fi"
        ),
    };
    let report = if report_branch { "sed -n 3p \"$m\"\n" } else { "" };
    format!(
        "{paths}\
         cd {cwd} || exit {EXIT_NO_REPO}\n\
         top=$(git rev-parse --show-toplevel 2>/dev/null) || {{ echo 'acc: not in a git repository' >&2; exit {EXIT_NO_REPO}; }}\n\
         prefix=$(git rev-parse --show-prefix)\n\
         if [ ! -d \"$wt\" ]; then\n\
         git check-ref-format --branch {br} >/dev/null 2>&1 || {{ echo 'acc: invalid branch name' >&2; exit {EXIT_BAD_BRANCH}; }}\n\
         {REMOTE}\
         {fetch}\
         {base} || {{ echo 'acc: no such commit' >&2; exit {EXIT_NO_REPO}; }}\n\
         mkdir -p \"$HOME\"/{ROOT}\n\
         if git show-ref -q --verify refs/heads/{br}; then\n\
         git worktree add \"$wt\" {br} >&2 || exit 1\n\
         else\n\
         git worktree add -b {br} \"$wt\" \"$base\" >&2 || exit 1\n\
         fi\n\
         printf '%s\\n%s\\n%s\\n' \"$base\" \"$top\" {br} >\"$m\"\n\
         fi\n\
         cd \"$wt/$prefix\" 2>/dev/null || cd \"$wt\" || exit 1\n\
         pwd -P\n\
         {report}",
        paths = paths(name),
        cwd = crate::detached::quote_path(cwd),
    )
}

/// The directory and branch from [`add_script_with`]'s output.
pub fn parse_add(out: &str) -> Option<(String, String)> {
    let mut lines = out.lines().map(str::trim).filter(|l| !l.is_empty());
    let dir = lines.next()?.to_owned();
    let branch = lines.next()?.to_owned();
    Some((dir, branch))
}

/// Script printing everything the session changed in worktree `name` as a
/// `git diff` (commits it made, edits not committed yet and new files),
/// for [`crate::item::parse_unified`].
pub fn diff_script(name: &str) -> String {
    format!(
        "{paths}{NEED_META}\
         base=$(sed -n 1p \"$m\")\n\
         cd \"$wt\" || exit {EXIT_NO_WORKTREE}\n\
         git diff --no-color --no-ext-diff -M \"$base\" --\n\
         git ls-files --others --exclude-standard | while IFS= read -r f; do\n\
         git diff --no-color --no-ext-diff --no-index -- /dev/null \"$f\"\n\
         done\n\
         true\n",
        paths = paths(name),
    )
}

/// Script that commits what the session changed in worktree `name` and
/// merges it into the branch checked out in the repository (a squash
/// commit with `squash`, else a merge). Prints the new commit. The
/// worktree stays, and later diffs count from here. On a conflict nothing
/// is merged and it exits [`EXIT_CONFLICT`].
pub fn merge_script(name: &str, message: &str, squash: bool) -> String {
    let msg = quote(message);
    let merge = if squash {
        format!(
            "git merge --squash \"$br\" >&2 || {{ git reset -q --merge; exit {EXIT_CONFLICT}; }}\n\
             git diff --cached --quiet || git $id commit -q -m {msg} || exit 1\n"
        )
    } else {
        format!(
            "git $id merge --no-edit -m {msg} \"$br\" >&2 || {{ git merge --abort 2>/dev/null; git reset -q --merge; exit {EXIT_CONFLICT}; }}\n"
        )
    };
    format!(
        "{paths}{NEED_META}\
         top=$(sed -n 2p \"$m\")\n\
         br=$(sed -n 3p \"$m\")\n\
         cd \"$wt\" || exit {EXIT_NO_WORKTREE}\n\
         {IDENTITY}\
         git add -A || exit 1\n\
         git diff --cached --quiet || git $id commit -q -m {msg} || exit 1\n\
         head=$(git rev-parse HEAD)\n\
         cd \"$top\" || exit 1\n\
         {merge}\
         printf '%s\\n%s\\n%s\\n' \"$head\" \"$top\" \"$br\" >\"$m\"\n\
         git rev-parse HEAD\n",
        paths = paths(name),
    )
}

/// Script that deletes worktree `name` and its branch, with every change
/// in it. Stop the session first.
pub fn discard_script(name: &str) -> String {
    format!(
        "{paths}{NEED_META}\
         top=$(sed -n 2p \"$m\")\n\
         br=$(sed -n 3p \"$m\")\n\
         git -C \"$top\" worktree remove --force \"$wt\" 2>/dev/null || rm -rf \"$wt\"\n\
         git -C \"$top\" worktree prune 2>/dev/null\n\
         git -C \"$top\" branch -D \"$br\" >/dev/null 2>&1\n\
         rm -f \"$m\"\n",
        paths = paths(name),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_checked_and_quoted() {
        assert!(valid_name("claude-abc_1"));
        assert!(!valid_name("../x") && !valid_name("") && !valid_name("a b"));
        let s = add_script("~/my repo", "s1", Some("main"));
        assert!(s.contains("\"$HOME\"/'my repo'"), "{s}");
        assert!(s.contains("'main^{commit}'"), "{s}");
        assert!(merge_script("s1", "it's done", false).contains("'it'\\''s done'"));
    }
}

/// The scripts against a real `git`. Unix only.
#[cfg(all(test, unix, feature = "drivers"))]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod git_tests {
    use super::*;
    use crate::item::{FileChangeKind, parse_unified};
    use std::path::Path;
    use std::process::Command;

    fn sh(home: &Path, script: &str) -> (String, Option<i32>) {
        let out = Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("sh");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            out.status.code(),
        )
    }

    fn repo(home: &Path) -> std::path::PathBuf {
        let r = home.join("proj");
        std::fs::create_dir_all(r.join("sub")).unwrap();
        std::fs::write(r.join("sub/a.txt"), "one\n").unwrap();
        std::fs::write(r.join("b.txt"), "keep\n").unwrap();
        let (_, code) = sh(
            home,
            &format!(
                "cd {} && git init -q -b main && git add -A && \
                 git -c user.name=t -c user.email=t@t commit -q -m init",
                r.display()
            ),
        );
        assert_eq!(code, Some(0));
        r
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        let home = std::env::temp_dir().join(format!("acc-wt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        home.canonicalize().unwrap()
    }

    #[test]
    fn add_diff_merge_and_discard() {
        let home = tmp("flow");
        let r = repo(&home);
        let sub = r.join("sub");
        let (out, code) = sh(&home, &add_script(&sub.to_string_lossy(), "s1", None));
        assert_eq!(code, Some(0));
        let wt = home.join(ROOT).join("s1");
        assert_eq!(out.trim(), wt.join("sub").to_string_lossy());
        // Adding again reuses it.
        assert_eq!(sh(&home, &add_script(&sub.to_string_lossy(), "s1", None)).0, out);

        // The agent edits, adds and commits; the user's checkout is untouched.
        std::fs::write(wt.join("sub/a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(wt.join("new.txt"), "fresh\n").unwrap();
        std::fs::remove_file(wt.join("b.txt")).unwrap();
        assert_eq!(std::fs::read_to_string(r.join("sub/a.txt")).unwrap(), "one\n");
        let (diff, code) = sh(&home, &diff_script("s1"));
        assert_eq!(code, Some(0));
        let mut files: Vec<_> = parse_unified(&diff, "")
            .into_iter()
            .map(|f| (f.path, f.kind))
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            files,
            [
                ("b.txt".to_owned(), FileChangeKind::Delete),
                ("new.txt".to_owned(), FileChangeKind::Add),
                ("sub/a.txt".to_owned(), FileChangeKind::Update),
            ]
        );

        let (head, code) = sh(&home, &merge_script("s1", "agent work", false));
        assert_eq!(code, Some(0), "{head}");
        assert_eq!(
            std::fs::read_to_string(r.join("sub/a.txt")).unwrap(),
            "one\ntwo\n"
        );
        assert!(r.join("new.txt").exists() && !r.join("b.txt").exists());
        // Later diffs count from the merge.
        assert_eq!(sh(&home, &diff_script("s1")).0, "");

        sh(&home, &discard_script("s1"));
        assert!(!wt.exists());
        let (branches, _) = sh(&home, &format!("git -C {} branch --list 'acc/*'", r.display()));
        assert!(branches.trim().is_empty(), "{branches}");
        assert_eq!(sh(&home, &diff_script("s1")).1, Some(EXIT_NO_WORKTREE as i32));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn add_with_takes_a_base_a_branch_and_fetches_the_remote_default() {
        let home = tmp("with");
        let up = repo(&home);
        let git = |dir: &Path, args: &str| {
            let (out, code) = sh(
                &home,
                &format!(
                    "cd {} && git -c user.name=t -c user.email=t@t {args}",
                    dir.display()
                ),
            );
            assert_eq!(code, Some(0), "git {args}: {out}");
            out.trim().to_owned()
        };
        let clone = home.join("clone");
        git(&home, &format!("clone -q {} clone", up.display()));
        // Upstream moves on after the clone; only a fetch sees it.
        std::fs::write(up.join("b.txt"), "newer\n").unwrap();
        git(&up, "commit -qam newer");
        let newer = git(&up, "rev-parse HEAD");
        let old = git(&clone, "rev-parse HEAD");
        let dir = clone.to_string_lossy().into_owned();
        let meta =
            |name: &str| std::fs::read_to_string(home.join(ROOT).join(format!("{name}.meta"))).unwrap();

        // Default base without fetching: the remote's default branch as last fetched.
        let (out, code) = sh(
            &home,
            &add_script_with(&dir, "w1", None, Some("feature/one"), false),
        );
        assert_eq!(code, Some(0), "{out}");
        let (path, branch) = parse_add(&out).unwrap();
        assert_eq!(path, home.join(ROOT).join("w1").to_string_lossy());
        assert_eq!(branch, "feature/one");
        assert_eq!(git(Path::new(&path), "rev-parse HEAD"), old);
        assert_eq!(git(Path::new(&path), "branch --show-current"), "feature/one");
        assert_eq!(meta("w1"), format!("{old}\n{dir}\nfeature/one\n"));

        // With fetch: the remote's latest, on the default branch name.
        let (out, code) = sh(&home, &add_script_with(&dir, "w2", None, None, true));
        assert_eq!(code, Some(0), "{out}");
        let (path, branch) = parse_add(&out).unwrap();
        assert_eq!(branch, "acc/w2");
        assert_eq!(git(Path::new(&path), "rev-parse HEAD"), newer);
        assert!(meta("w2").starts_with(&newer));

        // An explicit base; reusing reports the recorded branch.
        let (out, _) = sh(&home, &add_script_with(&dir, "w3", Some(&old), Some("b3"), false));
        assert_eq!(git(Path::new(&parse_add(&out).unwrap().0), "rev-parse HEAD"), old);
        let (again, _) = sh(&home, &add_script_with(&dir, "w3", None, Some("other"), true));
        assert_eq!(parse_add(&again).unwrap().1, "b3");

        // Bad branch names and bases are refused; add_script still prints one line.
        assert_eq!(
            sh(
                &home,
                &add_script_with(&dir, "w4", None, Some("bad..name"), false)
            )
            .1,
            Some(EXIT_BAD_BRANCH as i32)
        );
        assert_eq!(
            sh(&home, &add_script_with(&dir, "w5", Some("nope"), None, false)).1,
            Some(EXIT_NO_REPO as i32)
        );
        let (one, code) = sh(&home, &add_script(&dir, "w6", None));
        assert_eq!(code, Some(0));
        assert_eq!(one.lines().count(), 1, "{one}");
        assert!(meta("w6").ends_with("acc/w6\n"));
        // A repository without a remote starts from HEAD.
        let (out, code) = sh(
            &home,
            &add_script_with(&up.to_string_lossy(), "w7", None, None, true),
        );
        assert_eq!(code, Some(0), "{out}");
        assert_eq!(
            git(Path::new(&parse_add(&out).unwrap().0), "rev-parse HEAD"),
            newer
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn conflicts_merge_nothing_and_squash_makes_one_commit() {
        let home = tmp("conflict");
        let r = repo(&home);
        let dir = r.to_string_lossy().into_owned();
        sh(&home, &add_script(&dir, "c1", None));
        sh(&home, &add_script(&dir, "c2", None));
        let wt = home.join(ROOT);
        std::fs::write(wt.join("c1/b.txt"), "theirs\n").unwrap();
        std::fs::write(wt.join("c2/b.txt"), "mine\n").unwrap();
        assert_eq!(sh(&home, &merge_script("c1", "c1 work", true)).1, Some(0));
        let (log, _) = sh(&home, &format!("git -C {dir} log --format=%s"));
        assert_eq!(log, "c1 work\ninit\n");
        assert_eq!(
            sh(&home, &merge_script("c2", "c2 work", false)).1,
            Some(EXIT_CONFLICT as i32)
        );
        assert_eq!(std::fs::read_to_string(r.join("b.txt")).unwrap(), "theirs\n");
        let (status, _) = sh(&home, &format!("git -C {dir} status --porcelain"));
        assert!(status.trim().is_empty(), "{status}");

        assert_eq!(
            sh(&home, &add_script(&home.to_string_lossy(), "x", None)).1,
            Some(EXIT_NO_REPO as i32)
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
