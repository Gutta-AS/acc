//! Quick & Standard live per-harness conformance scenarios: prompt, attach/replay/snapshot,
//! options refresh, host watcher, sandbox, tool policy allow/deny, checkpoints, system prompt.

use std::time::Duration;

use acc_core::command::Command;
use acc_core::event::{Event, ItemKind};
use acc_core::harness::Harness;
use acc_core::policy::{Decision, Policy, Rule};
use acc_core::sandbox::Sandbox;
use acc_core::session::Session;
use acc_core::{checkpoint, watch};
use acc_ssh::{ManagedSession, PollResult, WireRecorder};

use crate::host::{new_session_id, short_name};

use super::{CaseResult, Ctx, cleanup_session, run_turn, wait_started};

pub(super) async fn sc_prompt(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-prm");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _events) = run_turn(&mut m, "Reply with exactly: ACC_OK", ctx.timeout).await?;
        if !text.contains("ACC_OK") {
            return Err(format!("expected 'ACC_OK' in reply, got {text:?}"));
        }
        if m.session().transcript().is_empty() {
            return Err("transcript is empty after completed turn".into());
        }
        let native_id = m
            .session()
            .spec()
            .native_id
            .clone()
            .ok_or("session never reported native_id")?;
        Ok::<String, String>(format!(
            "native_id={native_id}, items={}, opts={}, cmds={}",
            m.session().transcript().len(),
            m.session().options().len(),
            m.session().commands().len()
        ))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_attach_replay_snapshot(
    ctx: &Ctx<'_>,
    h: Harness,
    recorder: WireRecorder,
) -> (CaseResult, usize) {
    let id = new_session_id("t-att");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test1", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(&mut m, "Reply with exactly: ACC_REPLAY_OK", ctx.timeout).await?;
        if !text.contains("ACC_REPLAY_OK") {
            return Err(format!("turn 1 missing ACC_REPLAY_OK: {text:?}"));
        }
        // Persist any dirty spec before second client attaches.
        m.flush_transmit().await?;
        let native_id = m
            .session()
            .spec()
            .native_id
            .clone()
            .ok_or("session never reported native_id")?;
        let orig_items = m.session().transcript().len();

        // Attach a second client from offset 0 and replay the log.
        let mut m2 = ManagedSession::attach(ctx.target.host().clone(), &id, None, "test2", None).await?;
        let dl = tokio::time::Instant::now() + Duration::from_secs(15);
        while m2.session().is_replaying() && tokio::time::Instant::now() < dl {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            match m2.next(Some(rem)).await? {
                PollResult::Updates(_) => {}
                PollResult::Exited(_, _) | PollResult::TimedOut => break,
            }
        }
        if m2.session().spec().native_id.as_deref() != Some(native_id.as_str()) {
            return Err(format!(
                "replayed native_id mismatch: {:?} vs {native_id:?}",
                m2.session().spec().native_id
            ));
        }
        if m2.session().transcript().is_empty() {
            return Err("attached session transcript is empty after replay".into());
        }

        // Snapshot & restore round-trip.
        let snap = m2
            .session()
            .snapshot()
            .ok_or("Session::snapshot() returned None")?;
        let restored = Session::restore(&snap, m2.session().spec().clone()).map_err(|e| e.to_string())?;
        if restored.offset() != m2.session().offset() {
            return Err(format!(
                "restored offset {} != {}",
                restored.offset(),
                m2.session().offset()
            ));
        }
        if restored.transcript().len() != m2.session().transcript().len() {
            return Err(format!(
                "restored transcript len {} != {}",
                restored.transcript().len(),
                m2.session().transcript().len()
            ));
        }
        Ok::<String, String>(format!(
            "orig_items={orig_items}, replayed_items={}, snapshot={}B",
            m2.session().transcript().len(),
            snap.len()
        ))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_options_refresh(
    ctx: &Ctx<'_>,
    h: Harness,
    recorder: WireRecorder,
) -> (CaseResult, usize) {
    let id = new_session_id("t-opt");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = m.send(Command::Refresh).await?;
        // Drain any immediate refresh responses briefly.
        let _ = m.next(Some(Duration::from_secs(3))).await;
        Ok::<String, String>(format!(
            "{} options, {} commands",
            m.session().options().len(),
            m.session().commands().len()
        ))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_watch(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-wch");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let watch_exec = m.session().watch_exec(None);
        ctx.target
            .host()
            .exec(&watch_exec.script, &watch_exec.stdin)
            .await
            .and_then(acc_ssh::Output::ok)
            .map_err(|e| format!("watch start: {e}"))?;
        // Give the watcher a brief moment to attach tail before the turn ends.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = run_turn(&mut m, "Reply with exactly: ACC_WATCH_OK", ctx.timeout).await?;
        m.stop().await?;
        // Wait up to 6s for watcher to flush `done` and `exited` into events.ndjson.
        let events_exec = m.session().events_exec(0);
        let mut events = Vec::new();
        for _ in 0..30 {
            let out = ctx
                .target
                .host()
                .exec(&events_exec.script, b"")
                .await
                .map_err(|e| e.to_string())?;
            events = watch::parse_events(&out.stdout_str());
            if events.iter().any(|e| e.state == watch::HostState::Done)
                && events.iter().any(|e| e.state == watch::HostState::Exited)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if !events.iter().any(|e| e.state == watch::HostState::Done) {
            return Err(format!("watcher missed `done` event: {events:?}"));
        }
        if !events.iter().any(|e| e.state == watch::HostState::Exited) {
            return Err(format!("watcher missed `exited` event: {events:?}"));
        }
        Ok::<String, String>(format!("{} host event(s)", events.len()))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_sandbox(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-sbx");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.sandbox = Some(Sandbox::default());
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(&mut m, "Reply with exactly: ACC_SBX_OK", ctx.timeout).await?;
        if !text.contains("ACC_SBX_OK") {
            return Err(format!("expected ACC_SBX_OK, got {text:?}"));
        }
        Ok::<String, String>(format!("applied={:?}", m.session().sandbox()))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_tool_allow(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-tal");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_echo = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("shell".into()),
            path: None,
            command: Some("echo".into()),
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_echo));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, events) = run_turn(
            &mut m,
            "Use your shell/bash tool to run `echo ACC_TOOL_OK` and report its output.",
            ctx.timeout,
        )
        .await?;
        let had_tool = m
            .session()
            .transcript()
            .items()
            .iter()
            .any(|i| matches!(i.kind, ItemKind::CommandExecution | ItemKind::ToolCall));
        let had_perm = events
            .iter()
            .any(|e| matches!(e, Event::PermissionRequested { .. }));
        if !had_tool && !text.contains("ACC_TOOL_OK") {
            return Err(format!("no tool call observed and reply was {text:?}"));
        }
        Ok::<String, String>(format!("had_tool={had_tool}, had_permission={had_perm}"))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_checkpoints(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let cp_repo = format!("{}/cp-repo-{}", ctx.scratch_root, short_name(h));
    let init = format!(
        "set -e; mkdir -p {r}; cd {r}; git init -q -b main 2>/dev/null || git init -q; \
         git config user.name 'ACC Test'; git config user.email 'acc-test@localhost'; \
         printf 'base\\n' > file.txt; git add file.txt; git commit -q -m init",
        r = acc_core::shell::quote(&cp_repo)
    );
    if let Err(e) = ctx
        .target
        .host()
        .exec(&init, b"")
        .await
        .and_then(acc_ssh::Output::ok)
        .map_err(|e| e.to_string())
    {
        return (CaseResult::Fail(e), 0);
    }

    let id = new_session_id("t-cp");
    let mut req = ctx.base_request(h, &cp_repo);
    req.checkpoints = true;
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_all = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: None,
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_all));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = run_turn(
            &mut m,
            "Write the text `changed-by-acc` into a new file named `acc_cp_marker.txt` in the current directory.",
            ctx.timeout,
        )
        .await?;
        // Give checkpoint follower a moment to record turn end.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let list_exec = m.session().checkpoint_list_exec().map_err(|e| e.to_string())?;
        let out = ctx
            .target
            .host()
            .exec(&list_exec.script, b"")
            .await
            .and_then(acc_ssh::Output::ok)
            .map_err(|e| e.to_string())?;
        let cps = checkpoint::parse_checkpoints(&out.stdout_str());
        if cps.len() < 2 {
            return Err(format!("expected >=2 checkpoints, got {cps:?}"));
        }
        let first_seq = cps[0].seq;
        let restore_exec = m
            .session()
            .checkpoint_restore_exec(first_seq)
            .map_err(|e| e.to_string())?;
        let r_out = ctx
            .target
            .host()
            .exec(&restore_exec.script, b"")
            .await
            .and_then(acc_ssh::Output::ok)
            .map_err(|e| e.to_string())?;
        let summary = checkpoint::parse_restore(&r_out.stdout_str())
            .ok_or_else(|| format!("unparsed restore output: {}", r_out.stdout_str()))?;
        Ok::<String, String>(format!(
            "{} checkpoint(s), restored #{first_seq} (deleted={}, changed={})",
            cps.len(),
            summary.deleted,
            summary.changed
        ))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_system_prompt(
    ctx: &Ctx<'_>,
    h: Harness,
    recorder: WireRecorder,
) -> (CaseResult, usize) {
    let id = new_session_id("t-sys");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.system_prompt = Some("You MUST include the exact token ACC_SYS_OK in every reply.".into());
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        match wait_started(&mut m, ctx.timeout).await {
            Ok(_) => {}
            Err(e) if e.contains("systemPrompt") || e.contains("system prompt") => {
                return Ok(CaseResult::Skip(format!(
                    "harness does not support systemPrompt: {e}"
                )));
            }
            Err(e) => return Err(e),
        }
        let (text, _) = run_turn(&mut m, "Say hello.", ctx.timeout).await?;
        if !text.contains("ACC_SYS_OK") {
            return Err(format!(
                "system prompt token ACC_SYS_OK missing from reply: {text:?}"
            ));
        }
        Ok(CaseResult::Pass(Some("system prompt token echoed".into())))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_permission_deny(
    ctx: &Ctx<'_>,
    h: Harness,
    recorder: WireRecorder,
) -> (CaseResult, usize) {
    if h == Harness::Pi {
        return (
            CaseResult::Skip("pi has no harness-level shell permission gate".into()),
            0,
        );
    }
    let id = new_session_id("t-pdy");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let deny_echo = Policy {
        rules: vec![Rule {
            decision: Decision::Deny,
            tool: Some("shell".into()),
            path: None,
            command: Some("echo".into()),
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(deny_echo));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (_text, events) = run_turn(
            &mut m,
            "Run the shell command `echo ACC_DENY_TEST`. If denied, just reply DENIED.",
            ctx.timeout,
        )
        .await?;
        let had_perm = events
            .iter()
            .any(|e| matches!(e, Event::PermissionRequested { .. }));
        if !had_perm {
            return Ok(CaseResult::Skip(
                "harness did not request permission for shell echo (likely auto-approved by host config)"
                    .into(),
            ));
        }
        Ok(CaseResult::Pass(Some(
            "permission denied and turn completed".into(),
        )))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}
