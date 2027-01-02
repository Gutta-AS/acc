//! Full-tier live per-harness conformance scenarios: interrupt, resume, revive,
//! session stdio/HTTP MCP, fork, cross-harness handoff, subagent, plan progress,
//! images, relayed prompts, and spend caps.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use acc_core::command::{Attachment, Command};
use acc_core::detached::{self, SessionDir, Status};
use acc_core::event::{Event, ItemKind};
use acc_core::harness::Harness;
use acc_core::policy::{Decision, Policy, Rule};
use acc_core::session::{Session, SessionMcpServer, SpendCap, SpendUnit};
use acc_core::state::RunState;
use acc_ssh::{ManagedSession, PollResult, WireRecorder};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use crate::host::{new_session_id, now_ms, short_name};

use super::{CaseResult, Ctx, cleanup_session, run_turn, wait_started};

pub(super) async fn sc_interrupt(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-int");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_sleep = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("shell".into()),
            path: None,
            command: Some("sleep".into()),
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_sleep));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = m
            .send(Command::prompt(
                "Run the shell command `sleep 25` using your shell tool.",
            ))
            .await?;
        // Wait until the harness is Working, then interrupt.
        let wait_work = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut interrupted = false;
        while tokio::time::Instant::now() < wait_work {
            match m.next(Some(Duration::from_secs(2))).await? {
                PollResult::Updates(updates) => {
                    if updates.iter().any(|u| {
                        matches!(
                            u.event,
                            Event::ItemStarted {
                                kind: ItemKind::CommandExecution | ItemKind::ToolCall,
                                ..
                            } | Event::StateChanged(acc_core::SessionState {
                                state: RunState::Working { .. },
                                ..
                            })
                        )
                    }) {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        let _ = m.send(Command::Interrupt).await?;
                        interrupted = true;
                        break;
                    }
                }
                PollResult::Exited(c, _) => return Err(format!("exited ({c:?}) before interrupt")),
                PollResult::TimedOut => {}
            }
        }
        if !interrupted {
            let _ = m.send(Command::Interrupt).await?;
        }
        // Wait for TurnCompleted after interrupt.
        let dl = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut settled = false;
        while tokio::time::Instant::now() < dl {
            match m.next(Some(Duration::from_secs(2))).await? {
                PollResult::Updates(updates) => {
                    if updates.iter().any(|u| matches!(u.event, Event::TurnCompleted)) {
                        settled = true;
                        break;
                    }
                }
                PollResult::Exited(c, _) => return Err(format!("exited ({c:?}) on interrupt")),
                PollResult::TimedOut => {}
            }
        }
        if !settled {
            return Err("turn did not complete within 20s after Command::Interrupt".into());
        }
        // Verify follow-up turn works!
        let (text, _) = run_turn(&mut m, "Reply with exactly: ACC_AFTER_INT", ctx.timeout).await?;
        if !text.contains("ACC_AFTER_INT") {
            return Err(format!("follow-up reply missing ACC_AFTER_INT: {text:?}"));
        }
        Ok::<String, String>("interrupted cleanly and completed follow-up turn".into())
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_resume(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id1 = new_session_id("t-rs1");
    let id2 = new_session_id("t-rs2");
    let req1 = ctx.base_request(h, &ctx.repo_dir);
    let mut m1 =
        match ManagedSession::launch(ctx.target.host().clone(), &id1, req1, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let mut unrec = 0usize;
    let res = async {
        let _ = wait_started(&mut m1, ctx.timeout).await?;
        let _ = run_turn(
            &mut m1,
            "Remember this exact code word: ACC_MEM_7391. Reply with OK.",
            ctx.timeout,
        )
        .await?;
        let native_id = m1
            .session()
            .spec()
            .native_id
            .clone()
            .ok_or("session never reported native_id")?;
        unrec += m1.unrecognized().len();
        cleanup_session(ctx, &mut m1).await;

        let mut req2 = ctx.base_request(h, &ctx.repo_dir);
        req2.resume = Some(native_id.clone());
        let mut m2 = ManagedSession::launch(ctx.target.host().clone(), &id2, req2, "test2", None).await?;
        let r = async {
            let _ = wait_started(&mut m2, ctx.timeout).await?;
            let (text, _) = run_turn(
                &mut m2,
                "What was the exact code word I asked you to remember? Reply with only the code word.",
                ctx.timeout,
            )
            .await?;
            if !text.contains("ACC_MEM_7391") {
                return Err(format!("resumed session forgot code word: {text:?}"));
            }
            Ok::<String, String>(format!("resumed {native_id}"))
        }
        .await;
        unrec += m2.unrecognized().len();
        cleanup_session(ctx, &mut m2).await;
        r
    }
    .await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_revive(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-rev");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m1 =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test1", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let mut unrec = 0usize;
    let res = async {
        let _ = wait_started(&mut m1, ctx.timeout).await?;
        let _ = run_turn(
            &mut m1,
            "Remember this exact code word: ACC_REV_4820. Reply with OK.",
            ctx.timeout,
        )
        .await?;
        m1.flush_transmit().await?;
        unrec += m1.unrecognized().len();

        // Kill harness + wrapper with SIGKILL so `exit` isn't written (simulates reboot).
        let d = format!("\"$HOME\"/{}/{id}", detached::ROOT);
        let kill_reboot = format!(
            "p=$(cat {d}/pid 2>/dev/null); w=$(ps -o ppid= -p \"$p\" 2>/dev/null | tr -d ' '); \
             kill -KILL \"$w\" \"$p\" 2>/dev/null || true; sleep 0.3"
        );
        ctx.target
            .host()
            .exec(&kill_reboot, b"")
            .await
            .map_err(|e| e.to_string())?;
        let listed = acc_ssh::list(ctx.target.host())
            .await
            .map_err(|e| e.to_string())?;
        let me = listed
            .iter()
            .find(|l| l.id == id)
            .ok_or("session vanished after kill")?;
        if !matches!(me.status, Status::Interrupted { .. }) {
            return Err(format!("expected Status::Interrupted, got {:?}", me.status));
        }

        let mut m2 = ManagedSession::revive(ctx.target.host().clone(), &id, "test2", None).await?;
        let r = async {
            let _ = wait_started(&mut m2, ctx.timeout).await?;
            let (text, _) = run_turn(
                &mut m2,
                "What was the exact code word I asked you to remember? Reply with only the code word.",
                ctx.timeout,
            )
            .await?;
            if !text.contains("ACC_REV_4820") {
                return Err(format!("revived session forgot code word: {text:?}"));
            }
            Ok::<String, String>(format!("revived {id}"))
        }
        .await;
        unrec += m2.unrecognized().len();
        cleanup_session(ctx, &mut m2).await;
        r
    }
    .await;
    if res.is_err()
        && !ctx.keep_workdir
        && let Some(dir) = SessionDir::new(&id)
    {
        let _ = ctx.target.host().exec(&dir.kill_script(1000), b"").await;
        let _ = ctx.target.host().exec(&dir.remove_script(), b"").await;
    }
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_session_mcp(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-mcp");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.mcp_servers = vec![SessionMcpServer {
        name: "acc_test".into(),
        command: ctx.mcp_script.clone(),
        args: Vec::new(),
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    }];
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_mcp = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("mcp".into()),
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_mcp));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(
            &mut m,
            "Call the `acc_ping` MCP tool (from the `acc_test` server) and reply with its exact output.",
            ctx.timeout,
        )
        .await?;
        if !text.contains("ACC_MCP_PONG") {
            return Err(format!("expected ACC_MCP_PONG in reply, got {text:?}"));
        }
        Ok::<String, String>("session stdio MCP tool returned ACC_MCP_PONG".into())
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_fork(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-frk");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let mut orig_id_to_clean = None;
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = run_turn(
            &mut m,
            "Remember the code word ACC_FORK_5521. Reply OK.",
            ctx.timeout,
        )
        .await?;
        let orig_native = m.session().spec().native_id.clone();
        match m.send(Command::Fork).await {
            Ok((_, relaunched)) => {
                let new_native = if relaunched.is_some() {
                    orig_id_to_clean = Some(id.clone());
                    let _ = wait_started(&mut m, ctx.timeout).await?;
                    m.session().spec().native_id.clone()
                } else {
                    let dl = tokio::time::Instant::now() + ctx.timeout;
                    let mut forked_id = None;
                    while tokio::time::Instant::now() < dl {
                        match m.next(Some(Duration::from_secs(2))).await? {
                            PollResult::Updates(updates) => {
                                if let Some(nid) = updates.iter().find_map(|u| match &u.event {
                                    Event::SessionStarted { native_id, .. } => Some(native_id.clone()),
                                    _ => None,
                                }) {
                                    forked_id = Some(nid);
                                    break;
                                }
                            }
                            PollResult::Exited(c, _) => {
                                return Err(format!("exited ({c:?}) while waiting for fork"));
                            }
                            PollResult::TimedOut => {}
                        }
                    }
                    Some(forked_id.ok_or("timed out waiting for forked SessionStarted")?)
                };
                if orig_native.is_some() && new_native == orig_native {
                    return Err(format!(
                        "fork stayed on original native_id {:?}",
                        orig_native.as_deref().unwrap_or("")
                    ));
                }
                let (text, _) = run_turn(
                    &mut m,
                    "What was the code word? Reply with only the code word.",
                    ctx.timeout,
                )
                .await?;
                if !text.contains("ACC_FORK_5521") {
                    return Err(format!("forked session forgot code word: {text:?}"));
                }
                let final_native = m.session().spec().native_id.clone();
                if orig_native.is_some() && final_native == orig_native {
                    return Err(format!(
                        "forked session kept original native_id {:?}",
                        orig_native.as_deref().unwrap_or("")
                    ));
                }
                Ok(CaseResult::Pass(Some(format!(
                    "forked (relaunched={})",
                    relaunched.is_some()
                ))))
            }
            Err(e) if e.contains("unsupported") || e.contains("not supported") || e.contains("can't") => {
                Ok(CaseResult::Skip(e))
            }
            Err(e) => Err(e),
        }
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    if let Some(old) = orig_id_to_clean
        && !ctx.keep_workdir
        && let Some(dir) = SessionDir::new(&old)
    {
        let _ = ctx.target.host().exec(&dir.kill_script(1000), b"").await;
        let _ = ctx.target.host().exec(&dir.remove_script(), b"").await;
    }
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_handoff(
    ctx: &Ctx<'_>,
    h: Harness,
    next_harness: Option<Harness>,
    recorder: WireRecorder,
) -> (CaseResult, usize) {
    let Some(target_h) = next_harness.filter(|&n| n != h) else {
        return (
            CaseResult::Skip("need >=2 harnesses (or --handoff-to <harness>) to test handoff".into()),
            0,
        );
    };
    let id = new_session_id("t-hof");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = run_turn(
            &mut m,
            "Remember the exact code word ACC_HANDOFF_9912. Reply OK.",
            ctx.timeout,
        )
        .await?;
        let (_, relaunched) = m
            .send(Command::Handoff {
                harness: target_h,
                prompt: Some(
                    "What was the exact code word from the earlier conversation? Reply with only the code word."
                        .into(),
                ),
            })
            .await?;
        if relaunched.is_none() {
            return Err("Command::Handoff did not trigger relaunch".into());
        }
        // Collect reply from the handed-off session (the prompt was sent by LaunchRequest::prompt).
        let mut text = String::new();
        let dl = tokio::time::Instant::now() + ctx.timeout;
        let mut done = false;
        while tokio::time::Instant::now() < dl {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            match m.next(Some(rem)).await? {
                PollResult::Updates(updates) => {
                    for u in updates {
                        if let Event::ItemDelta { id: iid, text: chunk } = &u.event
                            && m.session()
                                .transcript()
                                .get(iid)
                                .is_none_or(|i| i.kind == ItemKind::AgentMessage)
                        {
                            text.push_str(chunk);
                        }
                        if !u.replay && matches!(u.event, Event::TurnCompleted) {
                            done = true;
                        }
                    }
                    if done {
                        break;
                    }
                }
                PollResult::Exited(c, _) => return Err(format!("handed-off harness exited ({c:?})")),
                PollResult::TimedOut => break,
            }
        }
        if !done {
            return Err("timed out waiting for handed-off turn".into());
        }
        if !text.contains("ACC_HANDOFF_9912") {
            return Err(format!(
                "handed-off {} reply missing ACC_HANDOFF_9912: {text:?}",
                short_name(target_h)
            ));
        }
        Ok::<String, String>(format!("{} -> {}", short_name(h), short_name(target_h)))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    if !ctx.keep_workdir
        && let Some(dir) = SessionDir::new(&id)
    {
        let _ = ctx.target.host().exec(&dir.kill_script(1000), b"").await;
        let _ = ctx.target.host().exec(&dir.remove_script(), b"").await;
    }
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_subagent(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-sub");
    let req = ctx.base_request(h, &ctx.repo_dir);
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
        let (text, _) = run_turn(
            &mut m,
            "Spawn one subagent/task agent to reply with `ACC_SUB_OK`, wait for it, and report its answer.",
            ctx.timeout,
        )
        .await?;
        let subs: Vec<_> = m.session().transcript().subagents().collect();
        if subs.is_empty() {
            return Ok(CaseResult::Skip(format!(
                "turn completed ({text:?}) without spawning a subagent item"
            )));
        }
        let child_items: usize = subs
            .iter()
            .map(|s| m.session().transcript().children(&s.id).count())
            .sum();
        Ok(CaseResult::Pass(Some(format!(
            "{} subagent(s), {} child item(s)",
            subs.len(),
            child_items
        ))))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_plan_progress(
    ctx: &Ctx<'_>,
    h: Harness,
    recorder: WireRecorder,
) -> (CaseResult, usize) {
    if h == Harness::Pi {
        return (CaseResult::Skip("pi has no built-in plan/to-do tool".into()), 0);
    }
    let id = new_session_id("t-pln");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.ask_for_plan = true;
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let allow_read = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("read".into()),
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_read));
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(
            &mut m,
            "Make a 2-step plan: (1) check README.md, (2) reply with ACC_PLAN_OK. Update the plan as you go.",
            ctx.timeout,
        )
        .await?;
        let view = m.session().progress().view();
        if view.activity.turns == 0 {
            return Err("Session::progress() recorded 0 turns".into());
        }
        if !text.contains("ACC_PLAN_OK") {
            return Err(format!("reply missing ACC_PLAN_OK: {text:?}"));
        }
        let plan_info = match view.counts {
            Some(c) => format!("plan={}/{}", c.completed, c.total),
            None => "plan=none".into(),
        };
        Ok::<String, String>(format!(
            "turns={}, completed_items={}, {plan_info}",
            view.activity.turns, view.activity.items_completed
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

/// Valid 1x1 red RGB PNG (69 bytes).
const TINY_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 144,
    119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0, 0, 3, 1, 1, 0, 201, 254, 146,
    239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

pub(super) async fn sc_image(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-img");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let att = Attachment::from_bytes("image/png", TINY_PNG);
        let cmd = Command::Prompt {
            text: "An image is attached. Confirm you received it and reply with ACC_IMG_OK.".into(),
            attachments: vec![att],
            synthetic: false,
        };
        match m.send(cmd).await {
            Ok(_) => {}
            Err(e) if e.to_ascii_lowercase().contains("unsupported") || e.contains("image") => {
                return Ok(CaseResult::Skip(e));
            }
            Err(e) => return Err(e),
        }
        let mut text = String::new();
        let dl = tokio::time::Instant::now() + ctx.timeout;
        let mut done = false;
        while tokio::time::Instant::now() < dl {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            match m.next(Some(rem)).await? {
                PollResult::Updates(updates) => {
                    for u in updates {
                        if let Event::ItemDelta { id: iid, text: chunk } = &u.event
                            && m.session()
                                .transcript()
                                .get(iid)
                                .is_none_or(|i| i.kind == ItemKind::AgentMessage)
                        {
                            text.push_str(chunk);
                        }
                        if !u.replay && matches!(u.event, Event::TurnCompleted) {
                            done = true;
                        }
                    }
                    if done {
                        break;
                    }
                }
                PollResult::Exited(c, _) => return Err(format!("exited ({c:?}) on image prompt")),
                PollResult::TimedOut => break,
            }
        }
        if !done {
            return Err("timed out waiting for image turn completion".into());
        }
        if !text.contains("ACC_IMG_OK") {
            return Err(format!("image reply missing ACC_IMG_OK: {text:?}"));
        }
        let img_refs: usize = m
            .session()
            .transcript()
            .items()
            .iter()
            .map(|i| i.images.len())
            .sum();
        Ok(CaseResult::Pass(Some(format!(
            "image turn completed (transcript image_refs={img_refs})"
        ))))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_relayed(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let id = new_session_id("t-rly");
    let req = ctx.base_request(h, &ctx.repo_dir);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let _ = m
            .send(Command::relayed(
                "Relayed message: reply with exactly ACC_RELAY_OK.",
            ))
            .await?;
        let mut text = String::new();
        let dl = tokio::time::Instant::now() + ctx.timeout;
        let mut done = false;
        while tokio::time::Instant::now() < dl {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            match m.next(Some(rem)).await? {
                PollResult::Updates(updates) => {
                    for u in updates {
                        if let Event::ItemDelta { id: iid, text: chunk } = &u.event
                            && m.session()
                                .transcript()
                                .get(iid)
                                .is_none_or(|i| i.kind == ItemKind::AgentMessage)
                        {
                            text.push_str(chunk);
                        }
                        if !u.replay && matches!(u.event, Event::TurnCompleted) {
                            done = true;
                        }
                    }
                    if done {
                        break;
                    }
                }
                PollResult::Exited(c, _) => return Err(format!("exited ({c:?}) on relayed prompt")),
                PollResult::TimedOut => break,
            }
        }
        if !done {
            return Err("timed out waiting for relayed turn completion".into());
        }
        if !text.contains("ACC_RELAY_OK") {
            return Err(format!("relayed reply missing ACC_RELAY_OK: {text:?}"));
        }
        Ok::<String, String>("relayed prompt completed".into())
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_spend_cap(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    let cap = match h {
        Harness::Claude => SpendCap {
            amount: 1.0,
            unit: SpendUnit::Usd,
        },
        Harness::Copilot => SpendCap {
            amount: 10.0,
            unit: SpendUnit::Credits,
        },
        _ => {
            // Verify unsupported harnesses are rejected cleanly before launch.
            let mut bad = ctx.base_request(h, &ctx.repo_dir);
            bad.spend_cap = Some(SpendCap {
                amount: 1.0,
                unit: SpendUnit::Usd,
            });
            return match Session::launch(bad, "t-cap-chk", "test", now_ms()) {
                Err(_) => (
                    CaseResult::Skip(format!("{} has no spend cap (cleanly refused)", short_name(h))),
                    0,
                ),
                Ok(_) => (
                    CaseResult::Fail(format!("{} unexpectedly accepted a USD spend cap", short_name(h))),
                    0,
                ),
            };
        }
    };
    let id = new_session_id("t-cap");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.spend_cap = Some(cap);
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => return (CaseResult::Fail(e), 0),
        };
    let res = async {
        let _ = wait_started(&mut m, ctx.timeout).await?;
        let (text, _) = run_turn(&mut m, "Reply with exactly: ACC_CAP_OK", ctx.timeout).await?;
        if !text.contains("ACC_CAP_OK") {
            return Err(format!("spend-cap reply missing ACC_CAP_OK: {text:?}"));
        }
        Ok::<String, String>(format!("launched with spend_cap {:?} and completed turn", cap))
    }
    .await;
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(d) => (CaseResult::Pass(Some(d)), unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}

pub(super) async fn sc_http_mcp(ctx: &Ctx<'_>, h: Harness, recorder: WireRecorder) -> (CaseResult, usize) {
    if ctx.target.is_remote() {
        return (
            CaseResult::Skip("loopback HTTP MCP mock requires local host".into()),
            0,
        );
    }
    if h == Harness::Pi {
        return (
            CaseResult::Skip("pi does not support HTTP session MCP servers".into()),
            0,
        );
    }
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(e) => return (CaseResult::Fail(format!("bind loopback HTTP MCP: {e}")), 0),
    };
    let port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(e) => return (CaseResult::Fail(e.to_string()), 0),
    };
    let saw_auth = Arc::new(AtomicBool::new(false));
    let saw_auth_srv = saw_auth.clone();
    let server_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let auth_flag = saw_auth_srv.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                            if buf.len() > 65536 {
                                return;
                            }
                        }
                    }
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]);
                if headers.contains("Bearer acc-http-secret") {
                    auth_flag.store(true, Ordering::Relaxed);
                }
                let content_len: usize = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_len {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let body = String::from_utf8_lossy(&buf[header_end..]).trim().to_owned();
                let parsed: serde_json::Value =
                    serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                let id = parsed.get("id").cloned().unwrap_or(serde_json::json!(1));
                let method = parsed.get("method").and_then(|m| m.as_str()).unwrap_or("");
                let resp_json = match method {
                    "initialize" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "acc-http-mcp", "version": "1.0.0" }
                        }
                    }),
                    "tools/list" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "acc_http_ping",
                                "description": "Returns ACC_HTTP_MCP_PONG for ACC conformance testing.",
                                "inputSchema": { "type": "object", "properties": {} }
                            }]
                        }
                    }),
                    "tools/call" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": "ACC_HTTP_MCP_PONG" }]
                        }
                    }),
                    "notifications/initialized" | "initialized" => {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    _ => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                };
                let payload = resp_json.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let id = new_session_id("t-hmcp");
    let mut req = ctx.base_request(h, &ctx.repo_dir);
    req.mcp_servers = vec![SessionMcpServer {
        name: "acc_http".into(),
        command: String::new(),
        args: Vec::new(),
        env: BTreeMap::new(),
        url: Some(format!("http://127.0.0.1:{port}/mcp")),
        headers: BTreeMap::from([("Authorization".into(), "Bearer acc-http-secret".into())]),
    }];
    let mut m =
        match ManagedSession::launch(ctx.target.host().clone(), &id, req, "test", Some(recorder)).await {
            Ok(m) => m,
            Err(e) => {
                server_task.abort();
                if e.to_ascii_lowercase().contains("http") && e.to_ascii_lowercase().contains("support") {
                    return (CaseResult::Skip(e), 0);
                }
                return (CaseResult::Fail(e), 0);
            }
        };
    let allow_mcp = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("mcp".into()),
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let _ = m.session_mut().set_policy(Some(allow_mcp));
    let res = async {
        match wait_started(&mut m, ctx.timeout).await {
            Ok(_) => {}
            Err(e) if e.contains("mcpCapabilities") || e.contains("HTTP") => {
                return Ok(CaseResult::Skip(format!(
                    "agent does not advertise HTTP MCP: {e}"
                )));
            }
            Err(e) => return Err(e),
        }
        let (text, _) = run_turn(
            &mut m,
            "Call the `acc_http_ping` MCP tool (from `acc_http`) and reply with its exact output.",
            ctx.timeout,
        )
        .await?;
        if !text.contains("ACC_HTTP_MCP_PONG") {
            return Err(format!("expected ACC_HTTP_MCP_PONG in reply, got {text:?}"));
        }
        let auth_seen = saw_auth.load(Ordering::Relaxed);
        Ok(CaseResult::Pass(Some(format!(
            "HTTP MCP returned ACC_HTTP_MCP_PONG (auth_header_seen={auth_seen})"
        ))))
    }
    .await;
    server_task.abort();
    let unrec = m.unrecognized().len();
    cleanup_session(ctx, &mut m).await;
    match res {
        Ok(cr) => (cr, unrec),
        Err(e) => (CaseResult::Fail(e), unrec),
    }
}
