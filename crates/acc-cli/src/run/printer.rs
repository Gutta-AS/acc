//! Event, item, state, usage, and transcript printer for `acc run`.

use std::collections::HashMap;
use std::io::Write as _;

use acc_core::command::OptionId;
use acc_core::event::{ItemKind, PlanStatus};
use acc_core::item::ItemDetail;
use acc_core::session::{Session, Update};
use acc_core::state::RunState;
use acc_core::{Event, Harness};

use crate::host::short_name;

/// Prints events as readable lines, Event NDJSON (`--json`), or Update NDJSON (`--updates-json`).
pub struct Printer {
    pub harness: Harness,
    pub json: bool,
    pub updates_json: bool,
    pub verbose: bool,
    kinds: HashMap<String, ItemKind>,
    mid_line: bool,
    pub last_request: Option<String>,
}

impl Printer {
    pub fn new(harness: Harness, json: bool, updates_json: bool, verbose: bool) -> Self {
        Self {
            harness,
            json,
            updates_json,
            verbose,
            kinds: HashMap::new(),
            mid_line: false,
            last_request: None,
        }
    }

    fn line(&mut self, text: &str) {
        if self.mid_line {
            println!();
            self.mid_line = false;
        }
        println!("{text}");
    }

    pub fn update(&mut self, update: &Update, session: &Session) {
        if let Event::PermissionRequested { request_id, .. } = &update.event {
            self.last_request = Some(request_id.clone());
        }
        if self.updates_json {
            println!("{}", serde_json::to_string(update).unwrap_or_default());
            return;
        }
        if self.json {
            println!("{}", serde_json::to_string(&update.event).unwrap_or_default());
            return;
        }
        self.event(&update.event, session);
    }

    fn event(&mut self, event: &Event, session: &Session) {
        match event {
            Event::SessionStarted { native_id, model, .. } => {
                let label = |m: &str| {
                    let def = session.options().iter().find(|o| o.id == OptionId::Model);
                    def.map_or(m, |d| d.label(m)).to_owned()
                };
                let model = model
                    .as_deref()
                    .map(|m| format!(" ({})", label(m)))
                    .unwrap_or_default();
                self.line(&format!("● session {native_id}{model}"));
                self.line(&format!(
                    "  resume later with: acc run {} --resume {native_id}",
                    short_name(self.harness)
                ));
            }
            Event::StateChanged(s) => {
                let state = match s.state {
                    RunState::Idle => "idle".to_owned(),
                    RunState::Working { progress: Some(p) } => format!("working {p}%"),
                    RunState::Working { progress: None } => "working".to_owned(),
                    RunState::Blocked { kind } => format!("blocked ({kind:?})").to_lowercase(),
                    RunState::Done => "done".to_owned(),
                    RunState::Waiting => "waiting for a background agent".to_owned(),
                    RunState::Error => "error".to_owned(),
                    RunState::Exited => "exited".to_owned(),
                };
                let msg = s.message.as_deref().map(|m| format!(": {m}")).unwrap_or_default();
                let view = session.progress().view();
                let prog = view
                    .counts
                    .map(|c| {
                        let step = view
                            .current_step
                            .map(|e| format!(" · {}", truncate(&e.content)))
                            .unwrap_or_default();
                        format!(" ({}/{}{step})", c.completed, c.total)
                    })
                    .unwrap_or_default();
                self.line(&format!("[state {state}{prog}{msg}]"));
            }
            Event::ItemStarted {
                id,
                kind,
                detail,
                parent,
                ..
            } => {
                self.kinds.insert(id.clone(), *kind);
                if self.mid_line {
                    println!();
                    self.mid_line = false;
                }
                if !matches!(
                    kind,
                    ItemKind::AgentMessage | ItemKind::UserMessage | ItemKind::Reasoning
                ) {
                    let prefix = if parent.is_some() { "  ↳" } else { "→" };
                    self.line(&format!("{prefix} {kind:?} {}", summary(detail)));
                }
            }
            Event::ItemDelta { id, text } => {
                let kind = self.kinds.get(id).copied();
                if matches!(kind, None | Some(ItemKind::AgentMessage)) {
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                    self.mid_line = !text.ends_with('\n');
                }
            }
            Event::ItemUpdated { id, detail, .. } if self.verbose => {
                self.line(&format!("↻ item {id} {}", summary(detail)));
            }
            Event::ItemCompleted { id, status, .. } if self.verbose => {
                self.line(&format!("✓ item {id} ({status:?})"));
            }
            Event::ItemApproval { id, approval } if self.verbose => {
                self.line(&format!("✓ approval {id}: {approval:?}"));
            }
            Event::AuthRequired { message, methods } => {
                self.line(&format!("! auth required: {message}"));
                for m in methods {
                    let desc = m.description.as_deref().unwrap_or("");
                    self.line(&format!("    {:<16} {} {desc}", m.id, m.name));
                }
                self.line("  authenticate with :authenticate <method-id>");
            }
            Event::PermissionRequested {
                request_id,
                kind,
                title,
                options,
                native,
                ..
            } => {
                self.line(&format!("? {kind:?}: {title}"));
                let qs = acc_core::question::parse(native);
                if !qs.is_empty() {
                    for (idx, q) in qs.iter().enumerate() {
                        self.line(&format!("  Q{}: {}", idx + 1, q.question));
                        for opt in &q.options {
                            self.line(&format!("      - {}", opt.label));
                        }
                    }
                    self.line(&format!(
                        "  answer with :answers [[\"...\"]]   (request {request_id})"
                    ));
                } else {
                    for o in options {
                        self.line(&format!("    {:<16} {}", o.id, o.label));
                    }
                    self.line(&format!(
                        "  answer with :answer <option-id>   (request {request_id})"
                    ));
                }
            }
            Event::PermissionResolved { request_id } => {
                if self.last_request.as_deref() == Some(request_id) {
                    self.last_request = None;
                }
            }
            Event::Usage(u) => {
                let mut parts = Vec::new();
                if let (Some(i), Some(o)) = (u.input_tokens, u.output_tokens) {
                    parts.push(format!("tokens in {i} out {o}"));
                }
                if let Some(c) = u.cost_usd {
                    parts.push(format!("${c:.4}"));
                }
                if let Some(other) = &u.other_cost {
                    parts.push(format!("{} {}", other.amount, other.currency));
                }
                match (u.context_used, u.context_window) {
                    (Some(used), Some(w)) => parts.push(format!("context {used}/{w}")),
                    (Some(used), None) => parts.push(format!("context {used}")),
                    _ => {}
                }
                if !parts.is_empty() {
                    self.line(&format!("[usage {}]", parts.join(", ")));
                }
            }
            Event::Quota(q) => {
                for w in &q.windows {
                    let pct = w
                        .used_percent
                        .map(|p| format!(" {p:.0}% used"))
                        .unwrap_or_default();
                    let status = w.status.as_deref().map(|s| format!(" {s}")).unwrap_or_default();
                    self.line(&format!("[quota {}{pct}{status}]", w.id));
                }
            }
            Event::Notice { message } => self.line(&format!("! {message}")),
            Event::TurnCompleted => self.line("✓ turn completed"),
            Event::TitleChanged { title } => self.line(&format!("[title {title}]")),
            Event::Panel(panel) => {
                self.line(&format!("▤ {}", panel.title));
                for section in &panel.sections {
                    if let Some(title) = &section.title {
                        self.line(&format!("  {title}"));
                    }
                    for row in &section.rows {
                        let value = row.value.as_deref().map(|v| format!(": {v}")).unwrap_or_default();
                        self.line(&format!("    {}{value}", row.label));
                    }
                }
            }
            Event::Plan(plan) => {
                self.line("☰ plan");
                for e in &plan.entries {
                    let mark = match e.status {
                        PlanStatus::Pending => ' ',
                        PlanStatus::InProgress => '~',
                        PlanStatus::Completed => 'x',
                    };
                    self.line(&format!("  [{mark}] {}", e.content));
                }
            }
            Event::PlanRemoved { id } if self.verbose => {
                self.line(&format!("[plan removed {id}]"));
            }
            Event::Goal { goal: Some(g) } => {
                self.line(&format!("[goal {}]", truncate(&g.objective)));
            }
            Event::TurnDiff { diff, .. } if self.verbose => {
                self.line(&format!("[turn-diff {} bytes]", diff.len()));
            }
            Event::Unrecognized { raw } if self.verbose => {
                self.line(&format!("[unrecognized {}]", truncate(&raw.to_string())));
            }
            Event::Native { kind, .. } if self.verbose => {
                self.line(&format!("[native {kind}]"));
            }
            Event::Exited { code } => self.line(&format!(
                "● exited ({})",
                code.map_or("signal".into(), |c| c.to_string())
            )),
            Event::CommandsChanged => {}
            Event::OptionsChanged => {
                let current: Vec<String> = session
                    .options()
                    .iter()
                    .filter_map(|o| {
                        let id = format!("{:?}", o.id).to_lowercase();
                        Some(format!("{id}={}", o.current_label()?))
                    })
                    .collect();
                if !current.is_empty() {
                    self.line(&format!("[options {}]", current.join(" ")));
                }
            }
            Event::ItemUpdated { .. }
            | Event::ItemCompleted { .. }
            | Event::ItemApproval { .. }
            | Event::PlanRemoved { .. }
            | Event::Goal { goal: None }
            | Event::TurnDiff { .. }
            | Event::Unrecognized { .. }
            | Event::Native { .. } => {}
        }
    }
}

fn summary(detail: &ItemDetail) -> String {
    let s = match detail {
        ItemDetail::Tool {
            tool,
            progress: Some(progress),
            ..
        } => format!("{tool}: {progress}"),
        ItemDetail::Tool { tool, title, .. } if title.is_empty() => tool.clone(),
        ItemDetail::Tool { tool, title, .. } => format!("{tool}: {title}"),
        ItemDetail::Command { command, .. } => command.clone(),
        ItemDetail::FileChange { files, .. } => files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        ItemDetail::Subagent { description, .. } => description.clone(),
        ItemDetail::Text => String::new(),
    };
    truncate(&s)
}

pub(super) fn truncate(s: &str) -> String {
    let s = s.replace('\n', " ");
    match s.char_indices().nth(100) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_on_character_boundaries() {
        assert_eq!(truncate("a\nb"), "a b");
        let exact = "é".repeat(100);
        assert_eq!(truncate(&exact), exact);
        assert_eq!(truncate(&"é".repeat(101)), format!("{exact}…"));
    }
}
