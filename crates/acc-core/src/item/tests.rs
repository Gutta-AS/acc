use super::harnesses::acp_task_output;
use super::*;
use serde_json::json;

#[test]
fn claude_edit_becomes_unpositioned_hunk() {
    let ext = json!({"name": "Edit", "input": {"file_path": "/p/a.rs", "old_string": "a\nb\n", "new_string": "a\nc\n"}});
    let ItemDetail::FileChange { files, .. } = detail(Harness::Claude, ItemKind::FileChange, &ext, "") else {
        panic!("file change")
    };
    assert_eq!(files[0].path, "/p/a.rs");
    assert_eq!((files[0].added, files[0].removed), (1, 1));
    assert_eq!(files[0].hunks[0].old_start, 0);
    let tags: Vec<_> = files[0].hunks[0].lines.iter().map(|l| l.tag).collect();
    assert_eq!(tags, [LineTag::Context, LineTag::Remove, LineTag::Add]);
}

#[test]
fn claude_bash_is_a_command_with_result_output() {
    let ext = json!({"name": "Bash", "input": {"command": "ls"}, "is_error": false,
            "content": [{"type": "text", "text": "a\nb"}]});
    assert_eq!(
        detail(Harness::Claude, ItemKind::CommandExecution, &ext, ""),
        ItemDetail::Command {
            tool: "Bash".into(),
            command: "ls".into(),
            cwd: None,
            output: "a\nb".into(),
            exit_code: None
        }
    );
}

#[test]
fn codex_file_change_parses_unified_hunks_and_moves() {
    let ext = json!({"type": "fileChange", "changes": [
            {"path": "src/x.rs", "kind": {"type": "update", "move_path": "src/y.rs"},
             "diff": "@@ -1,2 +1,2 @@\n a\n-b\n+c\n"},
            {"path": "new.txt", "kind": {"type": "add"}, "diff": "hello\nworld\n"}]});
    let ItemDetail::FileChange { files, .. } = detail(Harness::Codex, ItemKind::FileChange, &ext, "") else {
        panic!("file change")
    };
    assert_eq!(files[0].kind, FileChangeKind::Rename);
    assert_eq!(files[0].path, "src/y.rs");
    assert_eq!(files[0].old_path.as_deref(), Some("src/x.rs"));
    assert_eq!(files[0].hunks[0].new_start, 1);
    assert_eq!((files[0].added, files[0].removed), (1, 1));
    assert_eq!((files[1].kind, files[1].added), (FileChangeKind::Add, 2));
}

#[test]
fn codex_command_uses_aggregated_output_and_exit_code() {
    let ext = json!({"type": "commandExecution", "command": "cargo test", "cwd": "/w",
            "aggregatedOutput": "ok", "exitCode": 101});
    assert_eq!(
        detail(Harness::Codex, ItemKind::CommandExecution, &ext, "streamed"),
        ItemDetail::Command {
            tool: "commandExecution".into(),
            command: "cargo test".into(),
            cwd: Some("/w".into()),
            output: "ok".into(),
            exit_code: Some(101)
        }
    );
}

#[test]
fn acp_diff_content_is_a_positioned_file_change() {
    let ext = json!({"toolCallId": "t", "kind": "edit", "title": "Edit a.txt",
            "content": [{"type": "diff", "path": "/w/a.txt", "oldText": "1\n2\n3\n", "newText": "1\n2\n4\n"}]});
    let ItemDetail::FileChange { files, .. } = detail(Harness::Opencode, ItemKind::FileChange, &ext, "")
    else {
        panic!("file change")
    };
    assert_eq!(files[0].hunks[0].old_start, 1);
    assert_eq!((files[0].added, files[0].removed), (1, 1));
}

#[test]
fn acp_delete_diffs_remove_the_file() {
    let ext = json!({"toolCallId": "t", "kind": "delete", "title": "Delete a.txt",
            "content": [{"type": "diff", "path": "/w/a.txt", "oldText": "1\n2\n", "newText": ""}]});
    let ItemDetail::FileChange { files, .. } = detail(Harness::Antigravity, ItemKind::FileChange, &ext, "")
    else {
        panic!("file change")
    };
    assert_eq!(
        (files[0].kind, files[0].added, files[0].removed),
        (FileChangeKind::Delete, 0, 2)
    );
    // A null `newText` deletes whatever the tool kind.
    let ext = json!({"kind": "edit",
            "content": [{"type": "diff", "path": "/w/b.txt", "oldText": "x\n", "newText": null}]});
    let ItemDetail::FileChange { files, .. } = detail(Harness::Cursor, ItemKind::FileChange, &ext, "") else {
        panic!("file change")
    };
    assert_eq!((files[0].kind, files[0].removed), (FileChangeKind::Delete, 1));
    // A delete with no diff is the files it names.
    let ext = json!({"kind": "delete", "locations": [{"path": "/w/c.txt"}]});
    let ItemDetail::FileChange { files, .. } = detail(Harness::Antigravity, ItemKind::FileChange, &ext, "")
    else {
        panic!("file change")
    };
    assert_eq!(
        (files[0].path.as_str(), files[0].kind),
        ("/w/c.txt", FileChangeKind::Delete)
    );
}

#[test]
fn antigravity_tools_by_name_and_input() {
    assert_eq!(ToolKind::of("run_command"), ToolKind::Shell);
    assert_eq!(ToolKind::of("read_file"), ToolKind::Read);
    assert_eq!(ToolKind::of("write_file"), ToolKind::Edit);
    assert_eq!(ToolKind::of("edit_file"), ToolKind::Edit);
    // The title is a summary agy writes; the command is `CommandLine`.
    let run = json!({"toolCallId": "c", "name": "run_command", "kind": "execute",
            "title": "Run Echo Acc Live Test",
            "rawInput": {"CommandLine": "echo hi", "Cwd": "/w", "WaitMsBeforeAsync": 5000}});
    assert_eq!(acp_tool_kind(&run), ItemKind::CommandExecution);
    let ItemDetail::Command { command, cwd, .. } =
        detail(Harness::Antigravity, ItemKind::CommandExecution, &run, "")
    else {
        panic!("command")
    };
    assert_eq!((command.as_str(), cwd.as_deref()), ("echo hi", Some("/w")));
    let read = json!({"name": "read_file", "kind": "read", "rawInput": {"Path": "/w/a.txt"}});
    let ItemDetail::Tool {
        kind, paths, title, ..
    } = detail(Harness::Antigravity, ItemKind::ToolCall, &read, "")
    else {
        panic!("tool")
    };
    assert_eq!(
        (kind, paths.as_slice(), title.as_str()),
        (ToolKind::Read, &["/w/a.txt".to_owned()][..], "/w/a.txt")
    );
    let write = json!({"name": "write_file", "kind": "edit", "rawInput": {"Path": "/w/n.txt"}});
    assert_eq!(acp_tool_kind(&write), ItemKind::FileChange);
    // An approval for `invoke_subagent` before its call starts.
    let sub = json!({"toolCallId": "s", "name": "invoke_subagent", "kind": "other",
            "title": "Run invoke_subagent",
            "rawInput": {"Prompt": "say hi", "Role": "Greeter", "TypeName": "self"}});
    let ItemDetail::Subagent { agent, prompt, .. } =
        ItemFeed::new(Harness::Antigravity).preview(Some("s"), ItemKind::ToolCall, &sub)
    else {
        panic!("subagent")
    };
    assert_eq!(
        (agent.as_deref(), prompt.as_deref()),
        (Some("Greeter"), Some("say hi"))
    );
}

#[test]
fn pi_edit_and_tool_output() {
    let ext = json!({"tool": "edit", "args": {"path": "a", "oldText": "x", "newText": "y"}});
    assert!(matches!(
        detail(Harness::Pi, ItemKind::FileChange, &ext, ""),
        ItemDetail::FileChange { .. }
    ));
    let ext = json!({"tool": "read", "args": {"path": "a"}, "result": {"content": [{"type": "text", "text": "body"}]}});
    assert_eq!(
        detail(Harness::Pi, ItemKind::ToolCall, &ext, ""),
        ItemDetail::Tool {
            tool: "read".into(),
            kind: ToolKind::Read,
            title: "a".into(),
            input: json!({"path": "a"}),
            output: Some("body".into()),
            paths: vec!["a".into()],
            progress: None,
        }
    );
}

#[test]
fn codex_web_search_and_unknown_items_have_their_arguments_as_input() {
    let ext = json!({"type": "webSearch", "id": "ws1", "query": "rust 2024", "status": "completed"});
    assert_eq!(
        detail(Harness::Codex, ItemKind::ToolCall, &ext, ""),
        ItemDetail::Tool {
            tool: "web_search".into(),
            kind: ToolKind::Fetch,
            title: "rust 2024".into(),
            input: json!({"query": "rust 2024"}),
            output: None,
            paths: vec![],
            progress: None,
        }
    );
    let ext = json!({"type": "imageView", "id": "iv1", "path": "/w/a.png",
            "startedAtMs": 1_700_000_000_000_u64, "completedAtMs": 1_700_000_000_250_u64});
    let ItemDetail::Tool {
        tool, input, paths, ..
    } = detail(Harness::Codex, ItemKind::ToolCall, &ext, "")
    else {
        panic!("tool")
    };
    assert_eq!(tool, "imageView");
    assert_eq!(input, json!({"path": "/w/a.png"}));
    assert_eq!(paths, ["/w/a.png"]);
    // 0.166 image generations may name a file instead of carrying `result`.
    let ext = json!({"type": "imageGeneration", "id": "ig1", "status": "completed",
            "revisedPrompt": "a cat", "fileId": "file_1", "inputImages": [], "generationId": "g1"});
    let ItemDetail::Tool { tool, input, .. } = detail(Harness::Codex, ItemKind::ToolCall, &ext, "") else {
        panic!("tool")
    };
    assert_eq!(tool, "imageGeneration");
    assert_eq!(input["fileId"], "file_1");
}

#[test]
fn feed_sends_the_whole_detail_with_every_frame() {
    let mut feed = ItemFeed::new(Harness::Codex);
    let mut out = Vec::new();
    feed.start(
        "c1",
        ItemKind::CommandExecution,
        None,
        json!({"type": "commandExecution", "id": "c1", "command": "ls", "cwd": "/w"}),
        &mut out,
    );
    feed.delta("c1", "a\n", &mut out);
    feed.delta("c1", "b\n", &mut out);
    feed.update("c1", json!({"status": "inProgress"}), &mut out);
    feed.complete("c1", json!({"status": "failed", "exitCode": 2}), &mut out);
    let command = |output: &str, exit_code| ItemDetail::Command {
        tool: "commandExecution".into(),
        command: "ls".into(),
        cwd: Some("/w".into()),
        output: output.into(),
        exit_code,
    };
    assert!(matches!(&out[0], Event::ItemStarted { detail, .. } if *detail == command("", None)));
    assert!(matches!(&out[3], Event::ItemUpdated { detail, .. } if *detail == command("a\nb\n", None)));
    assert!(
        matches!(&out[4], Event::ItemCompleted { status: ItemStatus::Failed, detail, .. }
            if *detail == command("a\nb\n", Some(2)))
    );
    // A frame for an item that never started stands on its own.
    let mut out = Vec::new();
    feed.complete("late", json!({"type": "webSearch", "query": "q"}), &mut out);
    assert!(
        matches!(&out[0], Event::ItemCompleted { detail: ItemDetail::Tool { tool, .. }, .. } if tool == "web_search")
    );
}

#[test]
fn feed_carries_the_times_the_harness_stamps() {
    let mut feed = ItemFeed::new(Harness::Codex);
    let mut out = Vec::new();
    feed.start(
            "c1",
            ItemKind::CommandExecution,
            None,
            json!({"type": "commandExecution", "id": "c1", "command": "ls", "startedAtMs": 1_700_000_000_000_u64}),
            &mut out,
        );
    feed.complete(
        "c1",
        json!({"status": "completed", "completedAtMs": 1_700_000_000_250_u64}),
        &mut out,
    );
    assert!(matches!(
        &out[0],
        Event::ItemStarted {
            started_at_ms: Some(1_700_000_000_000),
            ..
        }
    ));
    assert!(matches!(
        &out[1],
        Event::ItemCompleted {
            completed_at_ms: Some(1_700_000_000_250),
            ..
        }
    ));
    // No stamp, no time.
    let mut out = Vec::new();
    feed.start(
        "c2",
        ItemKind::CommandExecution,
        None,
        json!({"command": "ls"}),
        &mut out,
    );
    assert!(matches!(
        &out[0],
        Event::ItemStarted {
            started_at_ms: None,
            ..
        }
    ));
}

#[test]
fn codex_apply_patch_becomes_file_changes() {
    let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@ fn main\n-old\n+new\n ctx\n*** Add File: b.txt\n+one\n+two\n*** Delete File: c.txt\n*** End Patch";
    let ext = json!({"type": "fileChange", "changes": apply_patch_changes(patch)});
    let ItemDetail::FileChange { files, .. } = detail(Harness::Codex, ItemKind::FileChange, &ext, "") else {
        panic!("file change")
    };
    let summary: Vec<_> = files
        .iter()
        .map(|f| (f.path.as_str(), f.kind, f.added, f.removed))
        .collect();
    assert_eq!(
        summary,
        [
            ("src/a.rs", FileChangeKind::Update, 1, 1),
            ("b.txt", FileChangeKind::Add, 2, 0),
            ("c.txt", FileChangeKind::Delete, 0, 0),
        ]
    );
}

#[test]
fn claude_subagent_detail_unwraps_the_hand_back() {
    let ext = json!({"name": "Agent",
            "input": {"subagent_type": "Explore", "description": "Find it", "prompt": "Look for x"},
            "content": [{"type": "text", "text": "[Subagent hand-back] preamble. The report follows:\n  Found x\n  in a.rs"}],
            "result": {"status": "completed", "agentId": "a1", "resolvedModel": "claude-haiku-4-5"}});
    assert_eq!(
        detail(Harness::Claude, ItemKind::Subagent, &ext, ""),
        ItemDetail::Subagent {
            tool: "Agent".into(),
            agent: Some("Explore".into()),
            description: "Find it".into(),
            prompt: Some("Look for x".into()),
            child: Some("a1".into()),
            status: Some("completed".into()),
            output: Some("Found x\nin a.rs".into()),
            model: Some("claude-haiku-4-5".into()),
            background: false,
        }
    );
    // A background launch: no report yet, the task frames' summary instead.
    let ext = json!({"name": "Agent", "input": {"description": "Bg"},
            "content": [{"type": "text", "text": "Async agent launched successfully. agentId: a2"}],
            "task": {"task_id": "a2", "status": "running", "summary": "Reading files"}});
    let ItemDetail::Subagent {
        output,
        status,
        child,
        ..
    } = detail(Harness::Claude, ItemKind::Subagent, &ext, "")
    else {
        panic!()
    };
    assert_eq!(output.as_deref(), Some("Reading files"));
    assert_eq!(status.as_deref(), Some("running"));
    assert_eq!(child.as_deref(), Some("a2"));
}

#[test]
fn claude_subagent_report_from_its_handback() {
    let pointer = "This agent's report was delivered to you as a message from \"a3\" (its SubagentHandback call). Read it there; it is not repeated here.\n";
    let output = |task: Value| {
        let ext = json!({"name": "Agent", "input": {"description": "Bg"},
                "content": [{"type": "text", "text": format!("  {pointer}  \nagentId: a3")}],
                "task": task});
        let ItemDetail::Subagent { output, .. } = detail(Harness::Claude, ItemKind::Subagent, &ext, "")
        else {
            panic!()
        };
        output
    };
    let report = json!({"text": "Found x", "toolUseId": "toolu_h"});
    assert_eq!(
        output(json!({"summary": pointer, "handback": "send", "handback_report": report})).as_deref(),
        Some("Found x")
    );
    // Flagged by auto mode's review: the warning above the report.
    let flagged = json!({"text": "Found x", "note": "SECURITY WARNING: check it"});
    assert_eq!(
        output(json!({"handback": "flagged", "handback_report": flagged})).as_deref(),
        Some("SECURITY WARNING: check it\n\nFound x")
    );
    // Withheld: no report, and the pointer is none either.
    assert_eq!(output(json!({"summary": pointer, "handback": "withheld"})), None);
}

#[test]
fn acp_subagent_outputs_of_both_opencode_versions() {
    let v1 = "task_id: ses_abc (for resuming to continue this task if needed)\n\n<task_result>\nDone.\n</task_result>";
    assert_eq!(
        acp_task_output(v1),
        (Some("ses_abc".into()), Some("Done.".into()))
    );
    let v2 = "<subagent sessionID=\"ses_def\" state=\"completed\">\nFiles: a\n</subagent>";
    assert_eq!(
        acp_task_output(v2),
        (Some("ses_def".into()), Some("Files: a".into()))
    );
    assert_eq!(acp_task_output("plain"), (None, Some("plain".into())));
    assert!(acp_is_subagent(&json!({"title": "subagent", "rawInput": {}})));
    assert!(acp_is_subagent(
        &json!({"title": "x", "rawInput": {"subagent_type": "general", "prompt": "p"}})
    ));
    assert!(!acp_is_subagent(
        &json!({"title": "read", "rawInput": {"path": "a"}})
    ));
}

#[test]
fn pi_subagent_tool() {
    let ext = json!({"tool": "subagent", "args": {"agent": "scout", "task": "Map the repo"},
            "result": {"content": [{"type": "text", "text": "Mapped."}]}, "is_error": false});
    let ItemDetail::Subagent {
        agent,
        prompt,
        output,
        status,
        ..
    } = detail(Harness::Pi, ItemKind::Subagent, &ext, "")
    else {
        panic!()
    };
    assert_eq!(agent.as_deref(), Some("scout"));
    assert_eq!(prompt.as_deref(), Some("Map the repo"));
    assert_eq!(output.as_deref(), Some("Mapped."));
    assert_eq!(status.as_deref(), Some("completed"));
}

#[test]
fn git_diff_with_add_delete_and_rename() {
    let text = "diff --git a/a.txt b/a.txt\nindex 1..2 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n x\n-y\n+z\n w\n\
diff --git a/n.txt b/n.txt\nnew file mode 100644\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1 @@\n+new\n\
diff --git a/d.txt b/d.txt\ndeleted file mode 100644\n--- a/d.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n\\ No newline at end of file\n\
diff --git a/o.txt b/r.txt\nsimilarity index 100%\nrename from o.txt\nrename to r.txt\n";
    let files = parse_unified(text, "");
    let summary: Vec<_> = files
        .iter()
        .map(|f| (f.path.as_str(), f.kind, f.added, f.removed))
        .collect();
    assert_eq!(
        summary,
        [
            ("a.txt", FileChangeKind::Update, 1, 1),
            ("n.txt", FileChangeKind::Add, 1, 0),
            ("d.txt", FileChangeKind::Delete, 0, 1),
            ("r.txt", FileChangeKind::Rename, 0, 0),
        ]
    );
    assert_eq!(files[3].old_path.as_deref(), Some("o.txt"));
    assert_eq!(files[0].hunks[0].lines.len(), 4);
}
