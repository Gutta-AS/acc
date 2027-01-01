//! Interactive `:command` REPL line parser for `acc run`.

use acc_core::command::{Command, OptionId};
use acc_core::policy::Policy;
use acc_core::session::Session;

use crate::host::{parse_harness, read_image_attachment, tui_command};

use super::printer::Printer;

pub const HELP: &str = "\
type a prompt, or one of:
  :interrupt                         cancel the running turn
  :compact [hint]                    compact conversation context
  :new                               start a new conversation in the same process
  :fork                              fork the session (relaunches if needed, e.g. Claude)
  :rename <name>                     rename the session
  :review                            ask the harness to run a review
  :shell <cmd>                       run a harness shell command
  :refresh                           refresh options, commands, usage and quota
  :authenticate <method-id>          run ACP authentication method from AuthRequired
  :switch-account [name]             relaunch under another account profile (omit for default)
  :handoff <harness> [prompt]        hand off conversation to another harness
  :relayed <text>                    send a synthetic/relayed prompt
  :image <path> [prompt]             send a prompt with an inline image attachment
  :answer [request-id] <option-id>   answer a permission request (default: latest)
  :answers [request-id] <json>       answer multi-part questions, e.g. [[\"A\"],[\"B\",\"C\"]]
  :set <model|effort|mode|permission> <value>
  :invoke <name> [args]              run a slash command from :commands
  :policy <json|clear>               set or clear a live permission policy
  :snapshot [path]                   print or save Session::snapshot() JSON
  :commands  :options  :state  :spec :permissions  :progress
  :transcript  :subagents  :children <id>  :usage  :tui
  {\"type\": ...}                      any acc_core Command as JSON
end input (Ctrl-D) to finish after the current turn (or detach with --detach / --ssh)";

pub(super) enum LocalAction {
    None,
    Command(Command),
    SetPolicy(Option<Policy>),
    Snapshot(Option<String>),
}

pub(super) fn parse_interactive_line(line: &str, session: &Session, printer: &Printer) -> LocalAction {
    let line = line.trim();
    if line.is_empty() {
        return LocalAction::None;
    }
    if line.starts_with('{') {
        return match serde_json::from_str::<Command>(line) {
            Ok(cmd) => LocalAction::Command(cmd),
            Err(e) => {
                eprintln!("acc: invalid command JSON: {e}");
                LocalAction::None
            }
        };
    }
    let Some(rest) = line.strip_prefix(':') else {
        return LocalAction::Command(Command::prompt(line));
    };
    let (verb, tail) = match rest.split_once(char::is_whitespace) {
        Some((v, t)) => (v, t.trim()),
        None => (rest, ""),
    };
    match verb {
        "interrupt" => LocalAction::Command(Command::Interrupt),
        "refresh" => LocalAction::Command(Command::Refresh),
        "compact" => LocalAction::Command(Command::Compact {
            hint: (!tail.is_empty()).then(|| tail.to_owned()),
        }),
        "new" => LocalAction::Command(Command::New),
        "fork" => LocalAction::Command(Command::Fork),
        "review" => LocalAction::Command(Command::Review),
        "rename" => {
            if tail.is_empty() {
                eprintln!("acc: usage: :rename <name>");
                LocalAction::None
            } else {
                LocalAction::Command(Command::Rename {
                    name: tail.to_owned(),
                })
            }
        }
        "shell" => {
            if tail.is_empty() {
                eprintln!("acc: usage: :shell <command>");
                LocalAction::None
            } else {
                LocalAction::Command(Command::Shell {
                    command: tail.to_owned(),
                })
            }
        }
        "authenticate" => {
            if tail.is_empty() {
                eprintln!("acc: usage: :authenticate <method-id>");
                LocalAction::None
            } else {
                LocalAction::Command(Command::Authenticate {
                    method_id: tail.to_owned(),
                })
            }
        }
        "switch-account" => LocalAction::Command(Command::SwitchAccount {
            account: (!tail.is_empty()).then(|| tail.to_owned()),
        }),
        "relayed" => {
            if tail.is_empty() {
                eprintln!("acc: usage: :relayed <text>");
                LocalAction::None
            } else {
                LocalAction::Command(Command::relayed(tail))
            }
        }
        "handoff" => {
            let mut parts = tail.splitn(2, char::is_whitespace);
            let Some(h) = parts.next().filter(|s| !s.is_empty()) else {
                eprintln!("acc: usage: :handoff <harness> [prompt]");
                return LocalAction::None;
            };
            match parse_harness(h) {
                Ok(harness) => LocalAction::Command(Command::Handoff {
                    harness,
                    prompt: parts
                        .next()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                }),
                Err(e) => {
                    eprintln!("acc: {e}");
                    LocalAction::None
                }
            }
        }
        "image" => {
            let mut parts = tail.splitn(2, char::is_whitespace);
            let Some(path) = parts.next().filter(|s| !s.is_empty()) else {
                eprintln!("acc: usage: :image <path> [prompt]");
                return LocalAction::None;
            };
            match read_image_attachment(path) {
                Ok(att) => LocalAction::Command(Command::Prompt {
                    text: parts.next().unwrap_or("").trim().to_owned(),
                    attachments: vec![att],
                    synthetic: false,
                }),
                Err(e) => {
                    eprintln!("acc: {e}");
                    LocalAction::None
                }
            }
        }
        "answer" => {
            let mut words = tail.splitn(2, char::is_whitespace);
            match (
                words.next().filter(|s| !s.is_empty()),
                words.next().map(str::trim).filter(|s| !s.is_empty()),
            ) {
                (Some(r), Some(o)) => LocalAction::Command(Command::AnswerPermission {
                    request_id: r.to_owned(),
                    option_id: o.to_owned(),
                }),
                (Some(o), None) => match latest_request(session, printer) {
                    Some(r) => LocalAction::Command(Command::AnswerPermission {
                        request_id: r,
                        option_id: o.to_owned(),
                    }),
                    None => {
                        eprintln!("acc: no permission request is pending");
                        LocalAction::None
                    }
                },
                _ => {
                    eprintln!("acc: usage: :answer [request-id] <option-id>");
                    LocalAction::None
                }
            }
        }
        "answers" => {
            let (req_id, json_part) = if tail.starts_with('[') {
                (latest_request(session, printer), tail)
            } else {
                let mut words = tail.splitn(2, char::is_whitespace);
                (
                    words.next().filter(|s| !s.is_empty()).map(str::to_owned),
                    words.next().unwrap_or("").trim(),
                )
            };
            let Some(request_id) = req_id else {
                eprintln!("acc: no permission/question request is pending");
                return LocalAction::None;
            };
            match serde_json::from_str::<Vec<Vec<String>>>(json_part) {
                Ok(answers) => LocalAction::Command(Command::AnswerPermission {
                    request_id,
                    option_id: acc_core::question::encode(&answers),
                }),
                Err(e) => {
                    eprintln!("acc: expected JSON array of string arrays, e.g. [[\"A\"]]: {e}");
                    LocalAction::None
                }
            }
        }
        "invoke" => {
            let mut words = tail.splitn(2, char::is_whitespace);
            let Some(name) = words.next().filter(|s| !s.is_empty()) else {
                eprintln!("acc: usage: :invoke <name> [args]");
                return LocalAction::None;
            };
            LocalAction::Command(Command::Invoke {
                name: name.to_owned(),
                args: words.next().unwrap_or("").trim().to_owned(),
            })
        }
        "set" => {
            let mut words = tail.splitn(2, char::is_whitespace);
            let Some(id) = words.next().filter(|s| !s.is_empty()) else {
                eprintln!("acc: usage: :set <model|effort|mode|permission> <value>");
                return LocalAction::None;
            };
            let Some(value) = words.next().map(str::trim).filter(|s| !s.is_empty()) else {
                eprintln!("acc: usage: :set {id} <value>");
                return LocalAction::None;
            };
            let id = match id {
                "model" => OptionId::Model,
                "effort" => OptionId::Effort,
                "mode" => OptionId::Mode,
                "permission" => OptionId::Permission,
                other => {
                    eprintln!("acc: unknown option {other:?}");
                    return LocalAction::None;
                }
            };
            LocalAction::Command(Command::SetOption {
                id,
                value: value.to_owned(),
            })
        }
        "policy" => {
            if tail.is_empty() {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&session.policy()).unwrap_or_default()
                );
                LocalAction::None
            } else if tail.eq_ignore_ascii_case("clear") || tail.eq_ignore_ascii_case("none") {
                LocalAction::SetPolicy(None)
            } else {
                match serde_json::from_str::<Policy>(tail) {
                    Ok(p) => LocalAction::SetPolicy(Some(p)),
                    Err(e) => {
                        eprintln!("acc: invalid policy JSON: {e}");
                        LocalAction::None
                    }
                }
            }
        }
        "snapshot" => LocalAction::Snapshot((!tail.is_empty()).then(|| tail.to_owned())),
        "commands" => {
            println!(
                "{}",
                serde_json::to_string_pretty(session.commands()).unwrap_or_default()
            );
            LocalAction::None
        }
        "options" => {
            println!(
                "{}",
                serde_json::to_string_pretty(session.options()).unwrap_or_default()
            );
            LocalAction::None
        }
        "state" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&session.state()).unwrap_or_default()
            );
            LocalAction::None
        }
        "progress" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&session.progress().view()).unwrap_or_default()
            );
            LocalAction::None
        }
        "spec" => {
            println!(
                "{}",
                serde_json::to_string_pretty(session.spec()).unwrap_or_default()
            );
            LocalAction::None
        }
        "permissions" => {
            println!(
                "{}",
                serde_json::to_string_pretty(session.permissions()).unwrap_or_default()
            );
            LocalAction::None
        }
        "transcript" => {
            println!(
                "{}",
                serde_json::to_string_pretty(session.transcript().items()).unwrap_or_default()
            );
            LocalAction::None
        }
        "subagents" => {
            let list: Vec<_> = session.transcript().subagents().collect();
            println!("{}", serde_json::to_string_pretty(&list).unwrap_or_default());
            LocalAction::None
        }
        "children" => {
            if tail.is_empty() {
                eprintln!("acc: usage: :children <parent-item-id>");
            } else {
                let list: Vec<_> = session.transcript().children(tail).collect();
                println!("{}", serde_json::to_string_pretty(&list).unwrap_or_default());
            }
            LocalAction::None
        }
        "usage" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&session.usage_record()).unwrap_or_default()
            );
            LocalAction::None
        }
        "tui" => {
            println!("{}", tui_command(session.harness(), &session.spec().cwd));
            LocalAction::None
        }
        _ => {
            eprintln!("{HELP}");
            LocalAction::None
        }
    }
}

fn latest_request(session: &Session, printer: &Printer) -> Option<String> {
    session
        .permissions()
        .last()
        .map(|p| p.request_id.clone())
        .or_else(|| printer.last_request.clone())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use acc_core::Harness;
    use acc_core::session::LaunchRequest;

    use super::*;

    fn test_session() -> Session {
        let req = LaunchRequest {
            harness: Some(Harness::Claude),
            cwd: "/tmp".into(),
            ..LaunchRequest::default()
        };
        Session::launch(req, "t1", "cli", 0).unwrap().0
    }

    fn parse(line: &str, last_request: Option<&str>) -> Option<Command> {
        let s = test_session();
        let mut p = Printer::new(Harness::Claude, false, false, false);
        p.last_request = last_request.map(str::to_owned);
        match parse_interactive_line(line, &s, &p) {
            LocalAction::Command(c) => Some(c),
            _ => None,
        }
    }

    #[test]
    fn parses_all_interactive_commands() {
        assert_eq!(parse("  hi there ", None), Some(Command::prompt("hi there")));
        assert_eq!(parse(":interrupt", None), Some(Command::Interrupt));
        assert_eq!(
            parse(":compact focus on tests", None),
            Some(Command::Compact {
                hint: Some("focus on tests".into())
            })
        );
        assert_eq!(
            parse(":rename my-chat", None),
            Some(Command::Rename {
                name: "my-chat".into()
            })
        );
        assert_eq!(parse(":review", None), Some(Command::Review));
        assert_eq!(
            parse(":shell ls -la", None),
            Some(Command::Shell {
                command: "ls -la".into()
            })
        );
        assert_eq!(
            parse(":authenticate cursor_login", None),
            Some(Command::Authenticate {
                method_id: "cursor_login".into()
            })
        );
        assert_eq!(
            parse(":switch-account work", None),
            Some(Command::SwitchAccount {
                account: Some("work".into())
            })
        );
        assert_eq!(
            parse(":switch-account", None),
            Some(Command::SwitchAccount { account: None })
        );
        assert_eq!(
            parse(":relayed from other", None),
            Some(Command::relayed("from other"))
        );
        assert_eq!(
            parse(":handoff codex continue please", None),
            Some(Command::Handoff {
                harness: Harness::Codex,
                prompt: Some("continue please".into()),
            })
        );
        assert_eq!(
            parse(":set model opus", None),
            Some(Command::SetOption {
                id: OptionId::Model,
                value: "opus".into()
            })
        );
        assert_eq!(
            parse(":invoke review src/lib.rs", None),
            Some(Command::Invoke {
                name: "review".into(),
                args: "src/lib.rs".into()
            })
        );
        assert_eq!(
            parse(":answer allow", Some("r1")),
            Some(Command::AnswerPermission {
                request_id: "r1".into(),
                option_id: "allow".into()
            })
        );
        assert_eq!(
            parse(":answers r2 [[\"Postgres\"],[\"A\",\"B\"]]", None),
            Some(Command::AnswerPermission {
                request_id: "r2".into(),
                option_id: r#"[["Postgres"],["A","B"]]"#.into()
            })
        );
        assert_eq!(parse("", None), None);
        assert_eq!(parse(":set colour red", None), None);
    }

    #[test]
    fn interactive_lines_reject_missing_or_bad_arguments() {
        for line in [
            ":rename",
            ":shell",
            ":authenticate",
            ":relayed",
            ":handoff",
            ":handoff emacs go",
            ":image",
            ":invoke",
            ":set model",
            ":answer",
            ":answer allow",
            ":answers [[\"A\"]]",
            ":answers r1 nope",
            ":unknown",
            "{\"type\":\"nope\"}",
        ] {
            assert_eq!(parse(line, None), None, "{line}");
        }
    }

    #[test]
    fn interactive_lines_accept_json_and_explicit_requests() {
        let json = serde_json::to_string(&Command::Compact { hint: None }).unwrap();
        assert_eq!(parse(&json, None), Some(Command::Compact { hint: None }));
        assert_eq!(parse(":compact", None), Some(Command::Compact { hint: None }));
        assert_eq!(
            parse(":answer r2 deny", Some("r1")),
            Some(Command::AnswerPermission {
                request_id: "r2".into(),
                option_id: "deny".into()
            })
        );
        assert_eq!(
            parse(":answers [[\"A\"]]", Some("r1")),
            Some(Command::AnswerPermission {
                request_id: "r1".into(),
                option_id: r#"[["A"]]"#.into()
            })
        );
    }

    #[test]
    fn interactive_policy_sets_and_clears() {
        let session = test_session();
        let printer = Printer::new(Harness::Claude, false, false, false);
        let action = |line: &str| parse_interactive_line(line, &session, &printer);
        assert!(matches!(
            action(r#":policy {"rules":[]}"#),
            LocalAction::SetPolicy(Some(_))
        ));
        assert!(matches!(action(":policy CLEAR"), LocalAction::SetPolicy(None)));
        assert!(matches!(action(":policy clera"), LocalAction::None));
    }
}
