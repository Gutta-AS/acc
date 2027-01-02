//! Structured file diffs, unified diff parsing, and Codex `apply_patch` parsing.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use similar::{ChangeTag, TextDiff};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Add,
    Delete,
    Update,
    Rename,
}

/// The change to one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    /// The previous path, for renames.
    pub old_path: Option<String>,
    pub kind: FileChangeKind,
    pub hunks: Vec<Hunk>,
    pub added: u32,
    pub removed: u32,
}

/// A contiguous region of a diff. Line numbers are 1-based; 0 means unknown
/// (an edit reported as old/new snippets without its position in the file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineTag {
    Context,
    Add,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub tag: LineTag,
    pub text: String,
}

impl FileDiff {
    pub(super) fn new(path: String, kind: FileChangeKind, hunks: Vec<Hunk>) -> Self {
        let count = |tag| {
            hunks
                .iter()
                .flat_map(|h| &h.lines)
                .filter(|l| l.tag == tag)
                .count() as u32
        };
        Self {
            added: count(LineTag::Add),
            removed: count(LineTag::Remove),
            path,
            old_path: None,
            kind,
            hunks,
        }
    }

    /// The change from `old` to `new` text, with three lines of context.
    pub fn from_texts(path: &str, old: &str, new: &str, kind: FileChangeKind) -> Self {
        Self::new(
            path.to_owned(),
            kind,
            text_hunks(old, new, kind == FileChangeKind::Update),
        )
    }
}

/// Hunks between two texts. `positioned` is false for snippets whose place
/// in the file is unknown, which get line numbers of 0.
pub(super) fn text_hunks(old: &str, new: &str, positioned: bool) -> Vec<Hunk> {
    let diff = TextDiff::from_lines(old, new);
    diff.grouped_ops(3)
        .iter()
        .map(|group| {
            let mut lines = Vec::new();
            for op in group {
                for change in diff.iter_changes(op) {
                    let tag = match change.tag() {
                        ChangeTag::Equal => LineTag::Context,
                        ChangeTag::Insert => LineTag::Add,
                        ChangeTag::Delete => LineTag::Remove,
                    };
                    let text = change.value().trim_end_matches(['\n', '\r']).to_owned();
                    lines.push(DiffLine { tag, text });
                }
            }
            let (first, last) = (group.first(), group.last());
            let old_range = first
                .zip(last)
                .map(|(f, l)| (f.old_range().start, l.old_range().end));
            let new_range = first
                .zip(last)
                .map(|(f, l)| (f.new_range().start, l.new_range().end));
            let (os, oe) = old_range.unwrap_or_default();
            let (ns, ne) = new_range.unwrap_or_default();
            let start = |s: usize, len: usize| {
                if positioned && len > 0 {
                    s as u32 + 1
                } else if positioned {
                    s as u32
                } else {
                    0
                }
            };
            Hunk {
                old_start: start(os, oe - os),
                old_lines: (oe - os) as u32,
                new_start: start(ns, ne - ns),
                new_lines: (ne - ns) as u32,
                lines,
            }
        })
        .collect()
}

/// Every line of `text` as one hunk of additions (or removals).
pub(super) fn whole(text: &str, tag: LineTag) -> Vec<Hunk> {
    let lines: Vec<DiffLine> = text
        .lines()
        .map(|l| DiffLine {
            tag,
            text: l.to_owned(),
        })
        .collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let n = lines.len() as u32;
    let (old, new) = if tag == LineTag::Add {
        ((0, 0), (1, n))
    } else {
        ((1, n), (0, 0))
    };
    vec![Hunk {
        old_start: old.0,
        old_lines: old.1,
        new_start: new.0,
        new_lines: new.1,
        lines,
    }]
}

/// Parses a unified diff (`git diff` output, or one file's hunks) into files.
/// Hunks before any file header are reported under `default_path`.
pub fn parse_unified(text: &str, default_path: &str) -> Vec<FileDiff> {
    struct Open {
        path: String,
        old_path: Option<String>,
        kind: FileChangeKind,
        hunks: Vec<Hunk>,
    }
    fn close(open: Option<Open>, out: &mut Vec<FileDiff>) {
        if let Some(o) = open {
            let mut f = FileDiff::new(o.path, o.kind, o.hunks);
            f.old_path = o.old_path;
            out.push(f);
        }
    }
    fn strip(p: &str) -> String {
        let p = p.split('\t').next().unwrap_or(p);
        p.strip_prefix("a/")
            .or_else(|| p.strip_prefix("b/"))
            .unwrap_or(p)
            .to_owned()
    }
    let mut out = Vec::new();
    let mut open: Option<Open> = None;
    let mut minus: Option<String> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            close(open.take(), &mut out);
            let path = rest.split(" b/").last().unwrap_or(rest).to_owned();
            open = Some(Open {
                path,
                old_path: None,
                kind: FileChangeKind::Update,
                hunks: Vec::new(),
            });
        } else if let Some(p) = line.strip_prefix("--- ") {
            minus = Some(p.to_owned());
        } else if let Some(p) = line.strip_prefix("+++ ") {
            let old = minus.take().unwrap_or_default();
            let o = open.get_or_insert_with(|| Open {
                path: String::new(),
                old_path: None,
                kind: FileChangeKind::Update,
                hunks: Vec::new(),
            });
            if p.starts_with("/dev/null") {
                o.kind = FileChangeKind::Delete;
                o.path = strip(&old);
            } else {
                o.path = strip(p);
                if old.starts_with("/dev/null") {
                    o.kind = FileChangeKind::Add;
                }
            }
        } else if let Some(p) = line.strip_prefix("rename from ") {
            if let Some(o) = open.as_mut() {
                o.old_path = Some(p.to_owned());
                o.kind = FileChangeKind::Rename;
            }
        } else if let Some(p) = line.strip_prefix("rename to ") {
            if let Some(o) = open.as_mut() {
                o.path = p.to_owned();
            }
        } else if line.starts_with("new file mode") {
            if let Some(o) = open.as_mut() {
                o.kind = FileChangeKind::Add;
            }
        } else if line.starts_with("deleted file mode") {
            if let Some(o) = open.as_mut() {
                o.kind = FileChangeKind::Delete;
            }
        } else if let Some(header) = line.strip_prefix("@@ ") {
            let o = open.get_or_insert_with(|| Open {
                path: default_path.to_owned(),
                old_path: None,
                kind: FileChangeKind::Update,
                hunks: Vec::new(),
            });
            let (old, new) = parse_range_header(header);
            o.hunks.push(Hunk {
                old_start: old.0,
                old_lines: old.1,
                new_start: new.0,
                new_lines: new.1,
                lines: Vec::new(),
            });
        } else if let Some(hunk) = open.as_mut().and_then(|o| o.hunks.last_mut()) {
            let (tag, text) = match line.as_bytes().first() {
                Some(b'+') => (LineTag::Add, &line[1..]),
                Some(b'-') => (LineTag::Remove, &line[1..]),
                Some(b' ') => (LineTag::Context, &line[1..]),
                None => (LineTag::Context, ""),
                // `\ No newline at end of file` and unknown lines.
                _ => continue,
            };
            hunk.lines.push(DiffLine {
                tag,
                text: text.to_owned(),
            });
        }
    }
    close(open, &mut out);
    out
}

/// Converts a Codex `apply_patch` body (`*** Begin Patch` ... `*** End
/// Patch`) into the `changes` array Codex's app-server reports for file
/// changes, so rollouts and live sessions render the same way.
pub fn apply_patch_changes(patch: &str) -> Value {
    let mut changes: Vec<Value> = Vec::new();
    let mut cur: Option<(String, &'static str, Option<String>, Vec<String>)> = None;
    let flush = |cur: &mut Option<(String, &'static str, Option<String>, Vec<String>)>,
                 changes: &mut Vec<Value>| {
        if let Some((path, kind, mv, lines)) = cur.take() {
            let diff = if kind == "add" {
                lines
                    .iter()
                    .map(|l| l.strip_prefix('+').unwrap_or(l))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                lines.join("\n")
            };
            changes.push(serde_json::json!({
                "path": path,
                "kind": {"type": kind, "move_path": mv},
                "diff": diff,
            }));
        }
    };
    for line in patch.lines() {
        if let Some(p) = line.strip_prefix("*** Update File: ") {
            flush(&mut cur, &mut changes);
            cur = Some((p.trim().to_owned(), "update", None, Vec::new()));
        } else if let Some(p) = line.strip_prefix("*** Add File: ") {
            flush(&mut cur, &mut changes);
            cur = Some((p.trim().to_owned(), "add", None, Vec::new()));
        } else if let Some(p) = line.strip_prefix("*** Delete File: ") {
            flush(&mut cur, &mut changes);
            cur = Some((p.trim().to_owned(), "delete", None, Vec::new()));
        } else if let Some(p) = line.strip_prefix("*** Move to: ") {
            if let Some(c) = cur.as_mut() {
                c.2 = Some(p.trim().to_owned());
            }
        } else if line.starts_with("*** ") {
            // Begin/End Patch, End of File.
        } else if let Some(c) = cur.as_mut() {
            if line == "@@" || (line.starts_with("@@") && !line.starts_with("@@ -")) {
                c.3.push("@@ -0,0 +0,0 @@".to_owned());
            } else {
                c.3.push(line.to_owned());
            }
        }
    }
    flush(&mut cur, &mut changes);
    Value::Array(changes)
}

/// `-a,b +c,d @@ ...` → ((a, b), (c, d)). A missing count means 1.
fn parse_range_header(h: &str) -> ((u32, u32), (u32, u32)) {
    let range = |s: &str| {
        let mut it = s.splitn(2, ',');
        let start = it.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        let len = it.next().and_then(|n| n.parse().ok()).unwrap_or(1);
        (start, len)
    };
    let mut parts = h.split_whitespace();
    let old = parts
        .next()
        .and_then(|p| p.strip_prefix('-'))
        .map(range)
        .unwrap_or_default();
    let new = parts
        .next()
        .and_then(|p| p.strip_prefix('+'))
        .map(range)
        .unwrap_or_default();
    (old, new)
}
