//! `acc skills` and `acc mcp`: full `acc-loadout` CLI surface, locally or over `--ssh`.

use std::io::Read as _;
use std::process::ExitCode;

use acc_core::Harness;
use acc_loadout::Scope;
use acc_loadout::json::Json;
use acc_loadout::mcp::{self, McpServer, McpTransport};
use acc_loadout::skills::{self, LinkState};
use clap::{Args, Subcommand};

use crate::host::{HostArgs, Target, parse_harness, parse_kv, short_name};

#[derive(Debug, Clone, Args)]
pub struct SkillsArgs {
    #[command(subcommand)]
    pub command: SkillsCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SkillsCmd {
    /// List store skills, harness placements, and unmanaged harness skills.
    List {
        /// Project directory (omit for user scope).
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Print a store skill's SKILL.md.
    Read {
        name: String,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Write/create a store skill's SKILL.md from --file, --template, or stdin.
    Write {
        name: String,
        /// Read SKILL.md content from a local file.
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        /// Generate starter SKILL.md using `skills::template(name, description)`.
        #[arg(long, value_name = "DESCRIPTION")]
        template: Option<String>,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Delete a store skill and remove symlinks to it.
    Remove {
        name: String,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Symlink a store skill into one or more harnesses (default: all).
    Link {
        name: String,
        /// Target harness(es); omit to link all harnesses.
        #[arg(long = "harness", value_name = "HARNESS")]
        harnesses: Vec<String>,
        /// Replace foreign files/directories in the way.
        #[arg(long)]
        force: bool,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Remove harness symlinks to a store skill (default: all).
    Unlink {
        name: String,
        #[arg(long = "harness", value_name = "HARNESS")]
        harnesses: Vec<String>,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Move an unmanaged skill from a harness directory into the store and link it back.
    Adopt {
        harness: String,
        name: String,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Validate SKILL.md front matter (`skills::issues`).
    Validate {
        name: String,
        /// Path to SKILL.md (omit to read stdin).
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Args)]
pub struct McpArgs {
    #[command(subcommand)]
    pub command: McpCmd,
}

#[derive(Debug, Clone, Subcommand)]
pub enum McpCmd {
    /// List configured MCP servers for a harness (or all harnesses if omitted).
    List {
        /// Harness name; omit to list every harness.
        harness: Option<String>,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Add or update an MCP server in a harness's config file (with backup).
    Upsert {
        harness: String,
        /// Full `McpServer` JSON (alternative to --name/--command/--url flags).
        #[arg(long = "server-json", value_name = "JSON")]
        server_json: Option<String>,
        #[arg(long)]
        name: Option<String>,
        /// Stdio server command.
        #[arg(long)]
        command: Option<String>,
        /// Stdio server argument(s) (repeatable).
        #[arg(long = "arg")]
        args: Vec<String>,
        /// Stdio server environment variable `KEY=VAL` (repeatable).
        #[arg(long = "env")]
        env: Vec<String>,
        /// Remote HTTP/SSE server URL.
        #[arg(long)]
        url: Option<String>,
        /// Use SSE transport instead of streamable HTTP (with --url).
        #[arg(long)]
        sse: bool,
        /// HTTP/SSE header `KEY=VAL` (repeatable).
        #[arg(long = "header")]
        headers: Vec<String>,
        /// Save the server as disabled (where supported).
        #[arg(long)]
        disabled: bool,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Remove an MCP server from a harness's config file (with backup).
    Remove {
        harness: String,
        name: String,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Enable an MCP server in a harness's config file.
    Enable {
        harness: String,
        name: String,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Disable an MCP server in a harness's config file (where supported).
    Disable {
        harness: String,
        name: String,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Copy a portable MCP server definition from one harness to another.
    Copy {
        from: String,
        to: String,
        name: String,
        #[arg(long, value_name = "DIR")]
        project: Option<String>,
        #[command(flatten)]
        host: HostArgs,
    },
}

fn scope_of(project: Option<&str>) -> Scope {
    match project {
        Some(dir) => Scope::Project { dir: dir.to_owned() },
        None => Scope::User,
    }
}

fn resolve_harnesses(list: &[String]) -> Result<Vec<Harness>, String> {
    if list.is_empty() {
        return Ok(Harness::ALL.to_vec());
    }
    list.iter().map(|s| parse_harness(s)).collect()
}

pub fn run_skills(args: SkillsArgs) -> Result<ExitCode, String> {
    match args.command {
        SkillsCmd::List { project, json, host } => {
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let out = target.exec_ok(&skills::list_script(&scope), b"")?;
            let listing = skills::parse_listing(&out.stdout_str(), &scope);
            if json {
                println!("{}", serde_json::to_string_pretty(&listing).unwrap_or_default());
                return Ok(ExitCode::SUCCESS);
            }
            println!(
                "store: {}",
                if listing.store.is_empty() {
                    "(not created yet)"
                } else {
                    &listing.store
                }
            );
            if listing.skills.is_empty() {
                println!("  (no skills in store)");
            }
            for s in &listing.skills {
                let places: Vec<String> = s
                    .placements
                    .iter()
                    .map(|p| {
                        let st = match &p.state {
                            LinkState::Linked => "linked",
                            LinkState::Native => "native",
                            LinkState::Missing => "-",
                            LinkState::Foreign { .. } => "foreign",
                        };
                        format!("{}:{st}", short_name(p.harness))
                    })
                    .collect();
                println!("  {:<24} [{}]", s.name, places.join(" "));
                if !s.description().is_empty() {
                    println!("    {}", s.description());
                }
            }
            for place in &listing.places {
                if !place.unmanaged.is_empty() {
                    println!(
                        "unmanaged in {} ({}): {}",
                        short_name(place.harness),
                        place.dir,
                        place.unmanaged.join(", ")
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        SkillsCmd::Read { name, project, host } => {
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let script = skills::read_script(&scope, &name).map_err(|e| e.to_string())?;
            let out = target.exec_ok(&script, b"")?;
            print!("{}", out.stdout_str());
            Ok(ExitCode::SUCCESS)
        }
        SkillsCmd::Write {
            name,
            file,
            template,
            project,
            host,
        } => {
            let content = match (file, template) {
                (Some(_), Some(_)) => return Err("pass either --file or --template, not both".into()),
                (Some(path), None) => {
                    std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?
                }
                (None, Some(desc)) => skills::template(&name, &desc),
                (None, None) => {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| format!("read stdin: {e}"))?;
                    buf
                }
            };
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let script = skills::write_script(&scope, &name).map_err(|e| e.to_string())?;
            target.exec_ok(&script, content.as_bytes())?;
            println!("wrote skill {name}");
            Ok(ExitCode::SUCCESS)
        }
        SkillsCmd::Remove { name, project, host } => {
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let script = skills::remove_script(&scope, &name).map_err(|e| e.to_string())?;
            target.exec_ok(&script, b"")?;
            println!("removed skill {name}");
            Ok(ExitCode::SUCCESS)
        }
        SkillsCmd::Link {
            name,
            harnesses,
            force,
            project,
            host,
        } => {
            let hs = resolve_harnesses(&harnesses)?;
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let script = skills::link_script(&scope, &name, &hs, force).map_err(|e| e.to_string())?;
            target.exec_ok(&script, b"")?;
            println!("linked skill {name}");
            Ok(ExitCode::SUCCESS)
        }
        SkillsCmd::Unlink {
            name,
            harnesses,
            project,
            host,
        } => {
            let hs = resolve_harnesses(&harnesses)?;
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let script = skills::unlink_script(&scope, &name, &hs).map_err(|e| e.to_string())?;
            target.exec_ok(&script, b"")?;
            println!("unlinked skill {name}");
            Ok(ExitCode::SUCCESS)
        }
        SkillsCmd::Adopt {
            harness,
            name,
            project,
            host,
        } => {
            let h = parse_harness(&harness)?;
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let script = skills::adopt_script(&scope, h, &name).map_err(|e| e.to_string())?;
            target.exec_ok(&script, b"")?;
            println!("adopted skill {name} from {}", short_name(h));
            Ok(ExitCode::SUCCESS)
        }
        SkillsCmd::Validate { name, file, json } => {
            let md = match file {
                Some(path) => std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?,
                None => {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| format!("read stdin: {e}"))?;
                    buf
                }
            };
            let issues = skills::issues(&name, &md);
            if json {
                println!("{}", serde_json::to_string_pretty(&issues).unwrap_or_default());
            } else if issues.is_empty() {
                println!("ok: {name}");
            } else {
                for i in &issues {
                    let sev = if i.error { "error" } else { "warn" };
                    println!("[{sev}] {}", i.message);
                }
            }
            if issues.is_empty() {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::FAILURE)
            }
        }
    }
}

pub fn run_mcp(args: McpArgs) -> Result<ExitCode, String> {
    match args.command {
        McpCmd::List {
            harness,
            project,
            json,
            host,
        } => {
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let harnesses = match harness {
                Some(h) => vec![parse_harness(&h)?],
                None => Harness::ALL.to_vec(),
            };
            let mut all = Vec::new();
            for h in harnesses {
                let Some(read_script) = mcp::read_script(h, &scope) else {
                    continue;
                };
                let out = target.exec_ok(&read_script, b"")?;
                let text = out.stdout_str();
                match mcp::servers(h, &text) {
                    Ok(servers) => all.push((h, servers)),
                    Err(e) => {
                        if !json {
                            eprintln!("acc: {}: {e}", short_name(h));
                        }
                    }
                }
            }
            if json {
                let map: serde_json::Map<String, serde_json::Value> = all
                    .into_iter()
                    .map(|(h, srvs)| {
                        (
                            short_name(h),
                            serde_json::to_value(srvs).unwrap_or(serde_json::Value::Null),
                        )
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&map).unwrap_or_default());
                return Ok(ExitCode::SUCCESS);
            }
            for (h, servers) in all {
                println!("{}:", short_name(h));
                if servers.is_empty() {
                    println!("  (none)");
                    continue;
                }
                for s in servers {
                    let state = if s.enabled { "enabled" } else { "disabled" };
                    let desc = match &s.transport {
                        McpTransport::Stdio { command, args, .. } => {
                            format!("stdio {} {}", command, args.join(" "))
                        }
                        McpTransport::Http { url, .. } => format!("http {url}"),
                        McpTransport::Sse { url, .. } => format!("sse {url}"),
                        McpTransport::Unknown { what } => format!("unknown ({what})"),
                    };
                    println!("  {:<22} [{state:<8}] {desc}", s.name);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        McpCmd::Upsert {
            harness,
            server_json,
            name,
            command,
            args,
            env,
            url,
            sse,
            headers,
            disabled,
            project,
            host,
        } => {
            let h = parse_harness(&harness)?;
            let server = if let Some(raw) = server_json {
                serde_json::from_str::<McpServer>(&raw).map_err(|e| format!("invalid --server-json: {e}"))?
            } else {
                let name = name.ok_or("pass --name (or --server-json)")?;
                let transport = match (command, url) {
                    (Some(_), Some(_)) => return Err("pass either --command or --url, not both".into()),
                    (Some(cmd), None) => McpTransport::Stdio {
                        command: cmd,
                        args,
                        env: env.iter().map(|s| parse_kv(s)).collect::<Result<Vec<_>, _>>()?,
                    },
                    (None, Some(u)) => {
                        let hdrs = headers
                            .iter()
                            .map(|s| parse_kv(s))
                            .collect::<Result<Vec<_>, _>>()?;
                        if sse {
                            McpTransport::Sse {
                                url: u,
                                headers: hdrs,
                            }
                        } else {
                            McpTransport::Http {
                                url: u,
                                headers: hdrs,
                            }
                        }
                    }
                    (None, None) => return Err("pass --command (stdio) or --url (http/sse)".into()),
                };
                McpServer {
                    name,
                    transport,
                    enabled: !disabled,
                    extras: Json::Object(vec![]),
                }
            };
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let read_script = mcp::read_script(h, &scope)
                .ok_or_else(|| format!("{} has no MCP config at this scope", short_name(h)))?;
            let write_script = mcp::write_script(h, &scope)
                .ok_or_else(|| format!("{} has no MCP config at this scope", short_name(h)))?;
            let existing = target.exec_ok(&read_script, b"")?.stdout_str();
            let updated = mcp::upsert(h, &existing, &server).map_err(|e| e.to_string())?;
            target.exec_ok(&write_script, updated.as_bytes())?;
            println!("upserted MCP server {} in {}", server.name, short_name(h));
            Ok(ExitCode::SUCCESS)
        }
        McpCmd::Remove {
            harness,
            name,
            project,
            host,
        } => {
            let h = parse_harness(&harness)?;
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let read_script = mcp::read_script(h, &scope)
                .ok_or_else(|| format!("{} has no MCP config at this scope", short_name(h)))?;
            let write_script = mcp::write_script(h, &scope)
                .ok_or_else(|| format!("{} has no MCP config at this scope", short_name(h)))?;
            let existing = target.exec_ok(&read_script, b"")?.stdout_str();
            let updated = mcp::remove(h, &existing, &name).map_err(|e| e.to_string())?;
            target.exec_ok(&write_script, updated.as_bytes())?;
            println!("removed MCP server {name} from {}", short_name(h));
            Ok(ExitCode::SUCCESS)
        }
        McpCmd::Enable {
            harness,
            name,
            project,
            host,
        } => set_mcp_enabled(&harness, &name, true, project.as_deref(), &host),
        McpCmd::Disable {
            harness,
            name,
            project,
            host,
        } => set_mcp_enabled(&harness, &name, false, project.as_deref(), &host),
        McpCmd::Copy {
            from,
            to,
            name,
            project,
            host,
        } => {
            let src = parse_harness(&from)?;
            let dst = parse_harness(&to)?;
            let target = Target::connect(&host)?;
            let scope = scope_of(project.as_deref());
            let src_read = mcp::read_script(src, &scope)
                .ok_or_else(|| format!("{} has no MCP config at this scope", short_name(src)))?;
            let dst_read = mcp::read_script(dst, &scope)
                .ok_or_else(|| format!("{} has no MCP config at this scope", short_name(dst)))?;
            let dst_write = mcp::write_script(dst, &scope)
                .ok_or_else(|| format!("{} has no MCP config at this scope", short_name(dst)))?;
            let src_text = target.exec_ok(&src_read, b"")?.stdout_str();
            let server = mcp::servers(src, &src_text)
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|s| s.name == name)
                .ok_or_else(|| format!("MCP server {name:?} not found in {}", short_name(src)))?
                .portable();
            let dst_text = target.exec_ok(&dst_read, b"")?.stdout_str();
            let updated = mcp::upsert(dst, &dst_text, &server).map_err(|e| e.to_string())?;
            target.exec_ok(&dst_write, updated.as_bytes())?;
            println!(
                "copied MCP server {name} from {} to {}",
                short_name(src),
                short_name(dst)
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn set_mcp_enabled(
    harness: &str,
    name: &str,
    enabled: bool,
    project: Option<&str>,
    host: &HostArgs,
) -> Result<ExitCode, String> {
    let h = parse_harness(harness)?;
    let target = Target::connect(host)?;
    let scope = scope_of(project);
    let read_script = mcp::read_script(h, &scope)
        .ok_or_else(|| format!("{} has no MCP config at this scope", short_name(h)))?;
    let write_script = mcp::write_script(h, &scope)
        .ok_or_else(|| format!("{} has no MCP config at this scope", short_name(h)))?;
    let existing = target.exec_ok(&read_script, b"")?.stdout_str();
    let updated = mcp::set_enabled(h, &existing, name, enabled).map_err(|e| e.to_string())?;
    target.exec_ok(&write_script, updated.as_bytes())?;
    println!(
        "{} MCP server {name} in {}",
        if enabled { "enabled" } else { "disabled" },
        short_name(h)
    );
    Ok(ExitCode::SUCCESS)
}
