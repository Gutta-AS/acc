//! Host-tier conformance checks (zero LLM calls): probe, sandbox, worktree,
//! skills, MCP, policy settings, detached sessions, and account profiles.

use std::time::Duration;

use acc_accounts::{profile as acc_profile, status as acc_status};
use acc_core::detached::{self, FanInParser, FeedEntry, FeedPath, Status};
use acc_core::harness::{Availability, Harness, LaunchSpec, Protocol};
use acc_core::policy::{self, Decision, Rule};
use acc_core::worktree;
use acc_loadout::Scope;
use acc_loadout::json::Json;
use acc_loadout::mcp::{self, McpServer, McpTransport};
use acc_loadout::skills;
use acc_ssh::{Detached, Read, StreamMsg};

use crate::host::{new_session_id, short_name};

use super::{CaseResult, Ctx};

// ---- Host-tier scenarios (no LLM tokens) -----------------------------------

pub(super) fn run_host_scenario(ctx: &Ctx<'_>, name: &str, installed: &[Availability]) -> CaseResult {
    match name {
        "host.probe" => {
            let names: Vec<String> = installed
                .iter()
                .map(|a| format!("{} ({:?})", short_name(a.harness), a.compat))
                .collect();
            CaseResult::Pass(Some(format!(
                "{} installed: {}",
                installed.len(),
                if names.is_empty() {
                    "none".into()
                } else {
                    names.join(", ")
                }
            )))
        }
        "host.sandbox" => match ctx.target.block_on(ctx.target.host().probe_sandbox()) {
            Ok(s) => CaseResult::Pass(Some(format!("{} -> {:?}", s.os, s.applied))),
            Err(e) => CaseResult::Fail(e.to_string()),
        },
        "host.worktree" => test_host_worktree(ctx),
        "host.loadout.skills" => test_host_skills(ctx),
        "host.loadout.mcp" => test_host_mcp(ctx),
        "host.policy.settings" => test_host_policy_settings(ctx),
        "host.detached" => test_host_detached(ctx),
        "host.accounts" => test_host_accounts(ctx),
        other => CaseResult::Fail(format!("unknown host scenario {other:?}")),
    }
}

fn test_host_worktree(ctx: &Ctx<'_>) -> CaseResult {
    let wt_name = new_session_id("t-wt");
    let add = worktree::add_script_with(&ctx.repo_dir, &wt_name, Some("HEAD"), None, false);
    let out = match ctx.target.exec_ok(&add, b"") {
        Ok(o) => o,
        Err(e) => return CaseResult::Fail(format!("add: {e}")),
    };
    let Some((wt_dir, branch)) = worktree::parse_add(&out.stdout_str()) else {
        return CaseResult::Fail("parse_add returned None".into());
    };
    let res = (|| -> Result<String, String> {
        let touch = format!(
            "printf 'from-worktree\\n' > {}/wt_probe.txt",
            acc_core::shell::quote(&wt_dir)
        );
        ctx.target.exec_ok(&touch, b"")?;
        let diff_out = ctx.target.exec_ok(&worktree::diff_script(&wt_name), b"")?;
        let parsed = acc_core::item::parse_unified(&diff_out.stdout_str(), "");
        if !parsed.iter().any(|f| f.path.ends_with("wt_probe.txt")) {
            return Err(format!("diff missing wt_probe.txt: {parsed:?}"));
        }
        ctx.target.exec_ok(
            &worktree::merge_script(&wt_name, "test worktree merge", true),
            b"",
        )?;
        let verify = format!("test -f {}/wt_probe.txt", acc_core::shell::quote(&ctx.repo_dir));
        ctx.target.exec_ok(&verify, b"")?;
        Ok(format!("branch {branch}, {} diff file(s)", parsed.len()))
    })();
    let _ = ctx.target.exec_raw(&worktree::discard_script(&wt_name), b"");
    match res {
        Ok(msg) => CaseResult::Pass(Some(msg)),
        Err(e) => CaseResult::Fail(e),
    }
}

fn test_host_skills(ctx: &Ctx<'_>) -> CaseResult {
    let proj = format!("{}/skills-proj", ctx.scratch_root);
    if let Err(e) = ctx
        .target
        .exec_ok(&format!("mkdir -p {}", acc_core::shell::quote(&proj)), b"")
    {
        return CaseResult::Fail(e);
    }
    let scope = Scope::Project { dir: proj };
    let skill_name = "acc-test-skill";
    let md = skills::template(skill_name, "Temporary skill for ACC CLI test");
    let issues = skills::issues(skill_name, &md);
    if !issues.is_empty() {
        return CaseResult::Fail(format!("template had validation issues: {issues:?}"));
    }
    let res = (|| -> Result<String, String> {
        let write = skills::write_script(&scope, skill_name).map_err(|e| e.to_string())?;
        ctx.target.exec_ok(&write, md.as_bytes())?;
        let link =
            skills::link_script(&scope, skill_name, &[Harness::Claude], false).map_err(|e| e.to_string())?;
        ctx.target.exec_ok(&link, b"")?;
        let list_out = ctx.target.exec_ok(&skills::list_script(&scope), b"")?;
        let listing = skills::parse_listing(&list_out.stdout_str(), &scope);
        let found = listing
            .skills
            .iter()
            .find(|s| s.name == skill_name)
            .ok_or("skill missing from list")?;
        let linked = found
            .placements
            .iter()
            .any(|p| p.harness == Harness::Claude && p.state == skills::LinkState::Linked);
        if !linked {
            return Err(format!("expected Claude linked, got {:?}", found.placements));
        }
        let unlink =
            skills::unlink_script(&scope, skill_name, &[Harness::Claude]).map_err(|e| e.to_string())?;
        ctx.target.exec_ok(&unlink, b"")?;
        let remove = skills::remove_script(&scope, skill_name).map_err(|e| e.to_string())?;
        ctx.target.exec_ok(&remove, b"")?;
        Ok("write -> link -> list -> unlink -> remove".into())
    })();
    match res {
        Ok(msg) => CaseResult::Pass(Some(msg)),
        Err(e) => CaseResult::Fail(e),
    }
}

fn test_host_mcp(ctx: &Ctx<'_>) -> CaseResult {
    let proj = format!("{}/mcp-proj", ctx.scratch_root);
    if let Err(e) = ctx
        .target
        .exec_ok(&format!("mkdir -p {}", acc_core::shell::quote(&proj)), b"")
    {
        return CaseResult::Fail(e);
    }
    let scope = Scope::Project { dir: proj };
    let server = McpServer {
        name: "acc_test_srv".into(),
        transport: McpTransport::Stdio {
            command: "echo".into(),
            args: vec!["hi".into()],
            env: vec![("K".into(), "V".into())],
        },
        enabled: true,
        extras: Json::Object(vec![]),
    };
    let mut checked = 0usize;
    for h in Harness::ALL {
        let (Some(read_s), Some(write_s)) = (mcp::read_script(h, &scope), mcp::write_script(h, &scope))
        else {
            continue;
        };
        let res = (|| -> Result<(), String> {
            let before = ctx.target.exec_ok(&read_s, b"")?.stdout_str();
            let added = mcp::upsert(h, &before, &server).map_err(|e| e.to_string())?;
            ctx.target.exec_ok(&write_s, added.as_bytes())?;
            let reread = ctx.target.exec_ok(&read_s, b"")?.stdout_str();
            let srvs = mcp::servers(h, &reread).map_err(|e| e.to_string())?;
            if !srvs.iter().any(|s| s.name == server.name && s.enabled) {
                return Err(format!(
                    "{}: upserted server not read back: {srvs:?}",
                    short_name(h)
                ));
            }
            if mcp::supports_disable(h) {
                let dis = mcp::set_enabled(h, &reread, &server.name, false).map_err(|e| e.to_string())?;
                ctx.target.exec_ok(&write_s, dis.as_bytes())?;
                let check = ctx.target.exec_ok(&read_s, b"")?.stdout_str();
                let srvs = mcp::servers(h, &check).map_err(|e| e.to_string())?;
                if !srvs.iter().any(|s| s.name == server.name && !s.enabled) {
                    return Err(format!("{}: disable not persisted", short_name(h)));
                }
                let removed = mcp::remove(h, &check, &server.name).map_err(|e| e.to_string())?;
                ctx.target.exec_ok(&write_s, removed.as_bytes())?;
            } else {
                let removed = mcp::remove(h, &reread, &server.name).map_err(|e| e.to_string())?;
                ctx.target.exec_ok(&write_s, removed.as_bytes())?;
            }
            Ok(())
        })();
        if let Err(e) = res {
            return CaseResult::Fail(e);
        }
        checked += 1;
    }
    CaseResult::Pass(Some(format!("{checked} harness dialects round-tripped")))
}

fn test_host_policy_settings(ctx: &Ctx<'_>) -> CaseResult {
    let proj = format!("{}/policy-proj", ctx.scratch_root);
    if let Err(e) = ctx
        .target
        .exec_ok(&format!("mkdir -p {}", acc_core::shell::quote(&proj)), b"")
    {
        return CaseResult::Fail(e);
    }
    let rules = vec![Rule {
        decision: Decision::Allow,
        tool: Some("shell".into()),
        path: None,
        command: Some("echo".into()),
        read_only: false,
    }];
    // Only test project-scoped settings files (Claude, Cursor, opencode) so we
    // never touch ~/.codex/rules/default.rules in the user's real home dir.
    let mut synced = 0usize;
    for h in [Harness::Claude, Harness::Cursor, Harness::Opencode] {
        let (Some(read_s), Some(write_s)) = (
            policy::settings_read_script(h, &proj),
            policy::settings_write_script(h, &proj),
        ) else {
            continue;
        };
        let res = (|| -> Result<(), String> {
            let before = ctx.target.exec_ok(&read_s, b"")?.stdout_str();
            let (merged, skipped) =
                policy::merge_settings(h, &before, &rules, &proj).map_err(|e| e.to_string())?;
            if !skipped.is_empty() {
                return Err(format!("{}: skipped shell echo rule", short_name(h)));
            }
            ctx.target.exec_ok(&write_s, merged.as_bytes())?;
            let after = ctx.target.exec_ok(&read_s, b"")?.stdout_str();
            if after.trim().is_empty() {
                return Err(format!("{}: settings file empty after write", short_name(h)));
            }
            Ok(())
        })();
        if let Err(e) = res {
            return CaseResult::Fail(e);
        }
        synced += 1;
    }
    CaseResult::Pass(Some(format!("{synced} project settings dialects synced")))
}

fn test_host_detached(ctx: &Ctx<'_>) -> CaseResult {
    let id = new_session_id("t-det");
    let spec = LaunchSpec {
        program: "cat".into(),
        args: vec![],
        env: vec![],
        protocol: Protocol::Acp,
        sandbox: None,
    };
    let host = ctx.target.host().clone();
    let res = ctx.target.block_on(async {
        let pipe = Detached::launch(host.clone(), &id, &spec, "/tmp", None)
            .await
            .map_err(|e| format!("launch: {e}"))?;
        pipe.write(b"line-one\n")
            .await
            .map_err(|e| format!("write: {e}"))?;
        let mut got = Vec::new();
        while !got.ends_with(b"line-one\n") {
            match tokio::time::timeout(Duration::from_secs(10), pipe.read())
                .await
                .map_err(|_| "read timeout")?
                .map_err(|e| e.to_string())?
            {
                Read::Data(b) => got.extend(b),
                Read::Exited(c) => return Err(format!("exited early: {c:?}")),
            }
        }
        // Test fan_in_script on the same session log.
        let entries = vec![FeedEntry {
            key: "s".into(),
            path: FeedPath::SessionLog(id.clone()),
            offset: 0,
        }];
        let mut stream = host
            .open(&detached::fan_in_script(&entries))
            .await
            .map_err(|e| format!("fan-in open: {e}"))?;
        let mut parser = FanInParser::new(&entries);
        let mut saw_fan_in = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_fan_in && tokio::time::Instant::now() < deadline {
            if let Ok(StreamMsg::Stdout(bytes)) =
                tokio::time::timeout(Duration::from_secs(2), stream.recv()).await
            {
                for l in parser.feed(&bytes) {
                    if l.bytes == b"line-one\n" {
                        saw_fan_in = true;
                    }
                }
            }
        }
        drop(stream);
        let _ = pipe.stop().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(pipe.status().await, Ok(Status::Exited { .. })) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        let _ = pipe.remove().await;
        if !saw_fan_in {
            return Err("fan-in never saw line-one".into());
        }
        Ok::<String, String>("launch, write, read, fan-in, stop, remove".into())
    });
    match res {
        Ok(msg) => CaseResult::Pass(Some(msg)),
        Err(e) => CaseResult::Fail(e),
    }
}

fn test_host_accounts(ctx: &Ctx<'_>) -> CaseResult {
    let prof_name = format!("t-acc-{}", std::process::id());
    let create = match acc_profile::create_script(Harness::Claude, &prof_name) {
        Ok(s) => s,
        Err(e) => return CaseResult::Fail(format!("create_script: {e}")),
    };
    let remove = match acc_profile::remove_script(Harness::Claude, &prof_name) {
        Ok(s) => s,
        Err(e) => return CaseResult::Fail(format!("remove_script: {e}")),
    };
    let res = (|| -> Result<String, String> {
        ctx.target.exec_ok(&create, b"")?;
        let listed_out = ctx.target.exec_ok(&acc_profile::list_script(), b"")?;
        let listed = acc_profile::parse_list(&listed_out.stdout_str());
        if !listed
            .iter()
            .any(|p| p.harness == Harness::Claude && p.name == prof_name)
        {
            return Err(format!(
                "created profile {prof_name} missing from list: {listed:?}"
            ));
        }
        let status_out = ctx
            .target
            .exec_ok(&acc_status::status_script(Some(&prof_name)), b"")?;
        let parsed = acc_status::parse(&status_out.stdout_str());
        Ok(format!(
            "profile {prof_name} round-tripped ({} status row(s))",
            parsed.len()
        ))
    })();
    let _ = ctx.target.exec_raw(&remove, b"");
    match res {
        Ok(msg) => CaseResult::Pass(Some(msg)),
        Err(e) => CaseResult::Fail(e),
    }
}
