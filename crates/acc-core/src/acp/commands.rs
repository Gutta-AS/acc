//! Command dispatch, slash command invocation, option switching, and
//! harness-specific startup configuration for [`AcpDriver`].

use serde_json::json;

use crate::command::{Command, CommandInput, Exec, OptionId, validate_attachments};
use crate::driver::{Driver, DriverError};
use crate::event::Event;
use crate::harness::Harness;

use super::elicitation;
use super::helpers::{OPTION_COMMANDS, normalize_permission};
use super::options::{ConfigValue, Route, set_config_params};
use super::{AcpDriver, Pending, Phase};

impl AcpDriver {
    /// Runs a palette entry: ACC's own entries map to their commands, the
    /// agent's are sent as `/name args` prompt text.
    pub(super) fn invoke(&mut self, name: &str, args: &str) -> Result<Vec<u8>, DriverError> {
        let name = name.trim_start_matches('/');
        let entry = self.commands.iter().find(|e| e.name == name);
        if entry.is_some_and(|e| e.exec == Exec::Terminal) {
            return Err(self.unsupported("this command outside its terminal UI"));
        }
        match name {
            "interrupt" => self.command(Command::Interrupt),
            "new" | "clear" => self.command(Command::New),
            "fork" => self.command(Command::Fork),
            "summarize" if self.harness == Harness::Cursor => self.command(Command::Compact {
                hint: Some(args.to_owned()).filter(|a| !a.trim().is_empty()),
            }),
            "plan" | "ask" if self.harness == Harness::Cursor => self.command(Command::SetOption {
                id: OptionId::Mode,
                value: name.to_owned(),
            }),
            // An option picker the agent doesn't list as its own command.
            _ if entry.is_some_and(|e| matches!(e.input, CommandInput::Option { .. }))
                && let Some((id, ..)) = OPTION_COMMANDS.iter().find(|(_, n, _)| *n == name) =>
            {
                let value = args.trim();
                if value.is_empty() {
                    return Err(DriverError::MissingArgument("a value"));
                }
                self.command(Command::SetOption {
                    id: *id,
                    value: value.to_owned(),
                })
            }
            "compact" if self.harness == Harness::Opencode => self.command(Command::Compact {
                hint: Some(args.to_owned()).filter(|a| !a.trim().is_empty()),
            }),
            _ if self.harness_commands.iter().any(|c| c.name == name)
                || entry.is_some_and(|e| e.exec == Exec::Text) =>
            {
                let text = if args.is_empty() {
                    format!("/{name}")
                } else {
                    format!("/{name} {args}")
                };
                self.prompt(&text, &[])
            }
            _ => Err(DriverError::InvalidOption(name.to_owned())),
        }
    }

    /// `cfg.model` for a session just opened. Cursor, Copilot and Vibe already
    /// got it at launch (see [`launch_spec`]); for agents that only take the
    /// model as a config option or legacy field (opencode), nothing applies it
    /// otherwise, so every new session falls back to the agent's own default
    /// instead of what the caller asked for.
    pub(super) fn apply_startup_model(&mut self) -> Vec<u8> {
        if self.harness == Harness::Vibe {
            return Vec::new();
        }
        let Some(model) = self.cfg.model.clone() else {
            return Vec::new();
        };
        if self.opts.current_model().as_deref() == Some(model.as_str()) {
            return Vec::new();
        }
        self.set_option(OptionId::Model, model).unwrap_or_default()
    }

    /// Copilot's `allow_all` is a live config option; honour launch permission.
    pub(super) fn apply_startup_permission(&mut self) -> Vec<u8> {
        if self.harness == Harness::Antigravity {
            return self.apply_antigravity_mode();
        }
        if self.harness == Harness::Vibe {
            return self.apply_vibe_startup();
        }
        if self.harness != Harness::Copilot {
            return Vec::new();
        }
        let Some(raw) = self.cfg.permission.clone() else {
            return Vec::new();
        };
        let on = matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "auto" | "yolo" | "allow_all" | "allow-all" | "on" | "true"
        );
        let value = if on { "true" } else { "false" };
        if self
            .opts
            .defs
            .iter()
            .find(|d| d.id == OptionId::Permission)
            .and_then(|d| d.current.as_deref())
            == Some(value)
        {
            return Vec::new();
        }
        self.set_option(OptionId::Permission, value.into())
            .unwrap_or_default()
    }

    /// agy defaults new sessions to Auto (1.5.7), which edits files and runs
    /// sandboxed commands without a permission request. Start in the mode
    /// the caller asked for, or `default` when none, so acc's permission
    /// policy sees every request.
    pub(super) fn apply_antigravity_mode(&mut self) -> Vec<u8> {
        let want = self
            .cfg
            .permission
            .as_deref()
            .map_or_else(|| "default".to_owned(), |p| normalize_permission(self.harness, p));
        let Some(def) = self.opts.defs.iter().find(|d| d.id == OptionId::Mode) else {
            return Vec::new();
        };
        if def.current.as_deref() == Some(want.as_str()) || !def.values.contains(&want) {
            return Vec::new();
        }
        self.set_option(OptionId::Mode, want).unwrap_or_default()
    }

    /// Mistral Vibe exposes approval policy as ACP `mode` (`ask`,
    /// `accept-edits`, `smart-approve`, `auto-approve`) and custom agents as
    /// the `agent` config option. Honour any launch `permission` / `agent`
    /// once the session opens.
    pub(super) fn apply_vibe_startup(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(raw) = self.cfg.permission.clone() {
            let want = normalize_permission(self.harness, &raw);
            let apply = self
                .opts
                .defs
                .iter()
                .find(|d| d.id == OptionId::Mode)
                .is_some_and(|def| {
                    def.current.as_deref() != Some(want.as_str()) && def.values.contains(&want)
                });
            if apply && let Ok(bytes) = self.set_option(OptionId::Mode, want) {
                out.extend(bytes);
            }
        }
        if let Some(agent) = self
            .cfg
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_owned)
        {
            let apply = self.opts.config.iter().any(|opt| {
                opt.id == "agent"
                    && matches!(
                        &opt.value,
                        ConfigValue::Select { current, choices }
                            if current != &agent && choices.iter().any(|(v, _)| v == &agent)
                    )
            });
            if apply && let Ok(bytes) = self.set_config("agent", &agent) {
                out.extend(bytes);
            }
        }
        out
    }

    pub(super) fn set_option(&mut self, id: OptionId, value: String) -> Result<Vec<u8>, DriverError> {
        let route = self
            .opts
            .route(id)
            .cloned()
            .ok_or_else(|| self.unsupported("this option"))?;
        // Cursor takes a model at spawn; remember it for the next restart
        // whether or not the live switch below is honoured.
        if self.harness == Harness::Cursor && id == OptionId::Model {
            self.opts.spawn_model = Some(value.clone());
            self.opts.rebuild(self.harness);
        }
        if matches!(self.harness, Harness::Cursor | Harness::Opencode) && id == OptionId::Permission {
            self.opts.spawn_permission = Some(normalize_permission(self.harness, &value));
            self.cfg.permission = self.opts.spawn_permission.clone();
            self.opts.rebuild(self.harness);
            self.rebuild_commands();
        }
        match route {
            Route::SpawnFlag => Ok(Vec::new()),
            Route::Config { config_id, boolean } => {
                let sid = self.require_session()?;
                let params = set_config_params(&sid, &config_id, &value, boolean);
                Ok(self.request("session/set_config_option", params, Pending::SetConfig))
            }
            Route::LegacyMode => {
                let sid = self.require_session()?;
                Ok(self.request(
                    "session/set_mode",
                    json!({ "sessionId": sid, "modeId": value }),
                    Pending::SetMode { mode: value },
                ))
            }
            Route::LegacyModel => {
                let sid = self.require_session()?;
                Ok(self.request(
                    "session/set_model",
                    json!({ "sessionId": sid, "modelId": value }),
                    Pending::SetModel { model: value },
                ))
            }
        }
    }
}

impl AcpDriver {
    /// [`Driver::command`], before it notes that the agent has the next move.
    pub(super) fn dispatch(&mut self, cmd: Command) -> Result<Vec<u8>, DriverError> {
        match cmd {
            Command::Prompt {
                text, attachments, ..
            } => {
                validate_attachments(&attachments)?;
                // No session yet (still handshaking, opening, or waiting on
                // auth), or switching to a new/forked session: hold the prompt
                // instead of dropping it or sending it to the old session,
                // and flush it the moment the new session opens.
                let opening = self
                    .pending
                    .values()
                    .any(|p| matches!(p, Pending::NewSession | Pending::Fork));
                if (self.session_id.is_none() || self.switching || opening) && self.phase != Phase::Failed {
                    self.queued_prompts.push((text, attachments));
                    return Ok(Vec::new());
                }
                self.try_prompt(text, attachments)
            }
            Command::Interrupt => {
                let sid = self.require_session()?;
                // The spec requires answering open permission requests with
                // `cancelled` once the client cancels. Cancelling only stops
                // the turn, so background work keeps its requests; if the
                // agent stopped it too, it withdraws them.
                for (request_id, wait) in self.take_turn_requests() {
                    self.echoes.push(Event::PermissionResolved { request_id });
                    if wait.form.is_some() {
                        self.answer_form(wait.rpc_id, "cancel", None);
                    } else {
                        self.answer_permission(wait.rpc_id, json!({ "outcome": "cancelled" }));
                    }
                }
                let mut bytes = std::mem::take(&mut self.outgoing);
                bytes.extend(Self::notification("session/cancel", json!({ "sessionId": sid })));
                Ok(bytes)
            }
            Command::New => {
                if self.phase == Phase::Initializing || self.phase == Phase::Failed {
                    return Err(DriverError::NotStarted);
                }
                self.check_http_mcp()?;
                // Free the session left behind; the agent keeps it on disk.
                let mut bytes = match self.session_id.clone() {
                    Some(sid) if self.close_session => {
                        self.closed_session = Some(sid.clone());
                        self.request("session/close", json!({ "sessionId": sid }), Pending::Close)
                    }
                    _ => Vec::new(),
                };
                // The new session keeps the launch system prompt.
                let params = self.session_params(None);
                self.switching = true;
                bytes.extend(self.request("session/new", params, Pending::NewSession));
                Ok(bytes)
            }
            Command::Fork => {
                if !self.fork_session {
                    return Err(self.unsupported("fork"));
                }
                let sid = self.require_session()?;
                self.check_http_mcp()?;
                let params = self.session_params(Some(&sid));
                self.switching = true;
                Ok(self.request("session/fork", params, Pending::Fork))
            }
            Command::Compact { hint } => self.slash(
                &["compact", "summarize", "compress"],
                hint.as_deref().unwrap_or(""),
                "compact",
            ),
            Command::Rename { name } if self.set_title => {
                let sid = self.require_session()?;
                Ok(self.request(
                    "session/set_title",
                    json!({ "sessionId": sid, "title": name }),
                    Pending::SetTitle { title: name },
                ))
            }
            Command::Rename { name } => self.slash(&["rename"], &name, "rename"),
            Command::Review => self.slash(&["review"], "", "review"),
            Command::Shell { .. } => Err(self.unsupported("shell commands")),
            Command::Invoke { name, args } => self.invoke(&name, &args),
            Command::Authenticate { method_id } => {
                if self.phase == Phase::Initializing || self.phase == Phase::Failed {
                    return Err(DriverError::NotStarted);
                }
                if !self.auth_methods.iter().any(|m| m.id == method_id) {
                    return Err(DriverError::InvalidOption(method_id));
                }
                Ok(self.authenticate(&method_id))
            }
            // ACP agents push commands, options and usage as they change;
            // there is nothing to ask for.
            Command::Refresh => Ok(Vec::new()),
            Command::Handoff { .. } => Err(self.unsupported("handoff without a relaunch")),
            Command::SwitchAccount { .. } => Err(self.unsupported("an account switch without a relaunch")),
            Command::SetOption { id, value } => self.set_option(id, value),
            Command::AnswerPermission {
                request_id,
                option_id,
            } => {
                let wait = self
                    .permissions
                    .remove(&request_id)
                    .ok_or_else(|| DriverError::UnknownRequest(request_id.clone()))?;
                if wait.form.is_none() && !wait.option_ids.is_empty() && !wait.option_ids.contains(&option_id)
                {
                    self.permissions.insert(request_id.clone(), wait);
                    return Err(DriverError::InvalidOption(option_id));
                }
                // The state leaves `blocked` on the agent's next update,
                // which may be long in coming from background work.
                if self.in_background(&wait) {
                    let mut out = std::mem::take(&mut self.echoes);
                    self.unblock(&mut out);
                    self.echoes = out;
                }
                if let Some(schema) = &wait.form {
                    match option_id.as_str() {
                        "decline" | "cancel" => self.answer_form(wait.rpc_id, &option_id, None),
                        _ => {
                            let answers = crate::question::decode(&option_id);
                            let content = elicitation::content(schema, &answers);
                            self.answer_form(wait.rpc_id, "accept", Some(content));
                        }
                    }
                    return Ok(std::mem::take(&mut self.outgoing));
                }
                self.answer_permission(
                    wait.rpc_id,
                    json!({ "outcome": "selected", "optionId": option_id }),
                );
                Ok(std::mem::take(&mut self.outgoing))
            }
        }
    }
}
