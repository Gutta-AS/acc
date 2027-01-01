//! `acc fan-in`: follow multiple session logs, exits, events, or files on one stream.

use std::process::ExitCode;

use acc_core::detached::{self, FanInParser, FeedEntry, FeedPath};
use acc_ssh::StreamMsg;
use clap::Args;

use crate::host::{HostArgs, Target};

#[derive(Debug, Clone, Args)]
pub struct FanInArgs {
    /// Follow a session's log (`ID` or `ID:OFFSET`; repeatable).
    #[arg(long = "log", value_name = "ID[:OFFSET]")]
    pub logs: Vec<String>,
    /// Follow a session's exit file (`ID` or `ID:OFFSET`; repeatable).
    #[arg(long = "exit", value_name = "ID[:OFFSET]")]
    pub exits: Vec<String>,
    /// Follow a session's host events (`ID` or `ID:OFFSET`; repeatable).
    #[arg(long = "events", value_name = "ID[:OFFSET]")]
    pub events: Vec<String>,
    /// Follow an arbitrary file (`KEY=PATH` or `KEY=PATH:OFFSET`; repeatable).
    #[arg(long = "file", value_name = "KEY=PATH[:OFFSET]")]
    pub files: Vec<String>,
    /// Emit each line as JSON `{key, offset, line}`.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub host: HostArgs,
}

fn split_id_offset(s: &str) -> Result<(&str, u64), String> {
    match s.rsplit_once(':') {
        Some((id, off)) => Ok((id, off.parse().map_err(|_| format!("invalid offset {off:?}"))?)),
        None => Ok((s, 0)),
    }
}

pub fn run_fan_in(args: FanInArgs) -> Result<ExitCode, String> {
    let mut entries = Vec::new();
    for s in &args.logs {
        let (id, offset) = split_id_offset(s)?;
        entries.push(FeedEntry {
            key: format!("log:{id}"),
            path: FeedPath::SessionLog(id.to_owned()),
            offset,
        });
    }
    for s in &args.exits {
        let (id, offset) = split_id_offset(s)?;
        entries.push(FeedEntry {
            key: format!("exit:{id}"),
            path: FeedPath::SessionExit(id.to_owned()),
            offset,
        });
    }
    for s in &args.events {
        let (id, offset) = split_id_offset(s)?;
        entries.push(FeedEntry {
            key: format!("events:{id}"),
            path: FeedPath::SessionEvents(id.to_owned()),
            offset,
        });
    }
    for s in &args.files {
        let (key, rest) = s
            .split_once('=')
            .ok_or_else(|| format!("expected KEY=PATH[:OFFSET], got {s:?}"))?;
        let (path, offset) = split_id_offset(rest)?;
        entries.push(FeedEntry {
            key: key.to_owned(),
            path: FeedPath::File(path.to_owned()),
            offset,
        });
    }
    if entries.is_empty() {
        return Err("pass at least one --log, --exit, --events, or --file entry".into());
    }
    let target = Target::connect(&args.host)?;
    let script = detached::fan_in_script(&entries);
    let mut parser = FanInParser::new(&entries);
    target.block_on(async {
        let mut stream = target.host().open(&script).await.map_err(|e| e.to_string())?;
        loop {
            match stream.recv().await {
                StreamMsg::Stdout(bytes) => {
                    for line in parser.feed(&bytes) {
                        let text = String::from_utf8_lossy(&line.bytes);
                        if args.json {
                            let v = serde_json::json!({
                                "key": line.key,
                                "offset": line.offset,
                                "line": text.trim_end_matches('\n'),
                            });
                            println!("{}", serde_json::to_string(&v).unwrap_or_default());
                        } else {
                            print!("{}\t{text}", line.key);
                        }
                    }
                }
                StreamMsg::Stderr(_) => {}
                StreamMsg::Exited(_) | StreamMsg::Lost => break,
            }
        }
        Ok::<(), String>(())
    })?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_an_optional_offset_off_an_id() {
        assert_eq!(split_id_offset("s1"), Ok(("s1", 0)));
        assert_eq!(split_id_offset("s1:42"), Ok(("s1", 42)));
        // Only the last colon separates the offset, so paths may hold others.
        assert_eq!(split_id_offset("/tmp/a:b:7"), Ok(("/tmp/a:b", 7)));
        assert!(split_id_offset("s1:").is_err());
        assert!(split_id_offset("s1:-1").is_err());
    }
}
