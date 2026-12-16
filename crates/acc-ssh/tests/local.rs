//! `Host::local`: the same detached sessions on this machine, with `sh` instead of SSH. Sessions
//! live under the current user's `~/.acc/s` with unique ids and are removed afterwards.

#![cfg(all(unix, feature = "local"))]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use acc_core::harness::{LaunchSpec, Protocol};
use acc_ssh::{Detached, Error, Host, Read, Status, StreamMsg, list};
use tokio::time::timeout;

fn unique(name: &str) -> String {
    format!("t-local-{name}-{}", std::process::id())
}

#[tokio::test]
async fn runs_scripts_with_a_login_environment_only() {
    // Cargo sets this for the test process; a script on the host must not see it.
    assert!(std::env::var("CARGO_PKG_NAME").is_ok());
    let host = Host::local();
    assert!(host.is_local());
    host.connect().await.expect("nothing to dial");
    let out = host
        .exec(
            "read x; echo \"got $x\"; echo oops >&2; echo \"${CARGO_PKG_NAME:-none}\"; exit 3",
            b"hi\n",
        )
        .await
        .expect("exec");
    assert_eq!(out.stdout_str(), "got hi\nnone\n");
    assert_eq!(out.stderr, b"oops\n");
    assert_eq!(out.code, Some(3));
    let home = host.exec("echo \"$HOME\"", b"").await.expect("exec").stdout_str();
    assert_eq!(home.trim(), std::env::var("HOME").unwrap_or_default());
}

#[tokio::test]
async fn describes_itself_as_localhost() {
    let host = Host::local();
    assert_eq!(host.config().host, "localhost");
    assert!(!Host::new(host.config().clone()).is_local());
}

#[tokio::test]
async fn reports_a_signal_as_no_exit_code() {
    let out = Host::local().exec("kill -9 $$", b"").await.expect("exec");
    assert_eq!(out.code, None);
}

#[tokio::test]
async fn exec_ignores_input_the_script_never_reads() {
    // More than a pipe buffer, to a script that exits without reading it.
    let input = vec![b'x'; 1 << 20];
    let out = Host::local().exec("echo done", &input).await.expect("exec");
    assert_eq!(out.stdout_str(), "done\n");
    assert_eq!(out.code, Some(0));
}

/// Everything a stream sends until it ends: stdout, stderr and how it ended.
async fn drain(stream: &mut acc_ssh::Stream) -> (Vec<u8>, Vec<u8>, StreamMsg) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    loop {
        match timeout(Duration::from_secs(10), stream.recv())
            .await
            .expect("recv in time")
        {
            StreamMsg::Stdout(bytes) => out.extend(bytes),
            StreamMsg::Stderr(bytes) => err.extend(bytes),
            end => return (out, err, end),
        }
    }
}

#[tokio::test]
async fn streams_a_script_fed_through_its_stdin() {
    let host = Host::local();
    let mut stream = host
        .open("while read line; do echo \"out $line\"; echo \"err $line\" >&2; done; exit 7")
        .await
        .expect("open");
    stream.write(b"a\n").await.expect("write");
    stream.write(b"b\n").await.expect("write");
    stream.finish().await.expect("finish");
    let (out, err, end) = drain(&mut stream).await;
    assert_eq!(out, b"out a\nout b\n");
    assert_eq!(err, b"err a\nerr b\n");
    assert!(matches!(end, StreamMsg::Exited(Some(7))), "{end:?}");
}

#[tokio::test]
async fn refuses_writes_after_finish() {
    let host = Host::local();
    let mut stream = host.open("cat").await.expect("open");
    stream.finish().await.expect("finish");
    // Finishing twice is harmless.
    stream.finish().await.expect("finish again");
    assert!(matches!(stream.write(b"late").await, Err(Error::Disconnected)));
    let (out, _, end) = drain(&mut stream).await;
    assert!(out.is_empty());
    assert!(matches!(end, StreamMsg::Exited(Some(0))), "{end:?}");
}

#[tokio::test]
async fn streams_a_killed_script_as_exited_without_a_code() {
    let host = Host::local();
    let mut stream = host.open("echo up; kill -9 $$").await.expect("open");
    let (out, _, end) = drain(&mut stream).await;
    assert_eq!(out, b"up\n");
    assert!(matches!(end, StreamMsg::Exited(None)), "{end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drives_a_detached_session_on_this_machine() {
    let host = Arc::new(Host::local());
    let id = unique("cat");
    let spec = LaunchSpec {
        program: "cat".into(),
        args: vec![],
        env: vec![],
        protocol: Protocol::Acp,
        sandbox: None,
    };
    let pipe = Detached::launch(host.clone(), &id, &spec, "/tmp", None)
        .await
        .expect("launch");
    pipe.write(b"hello\n").await.expect("write");
    let mut got = Vec::new();
    while !got.ends_with(b"hello\n") {
        match timeout(Duration::from_secs(10), pipe.read())
            .await
            .expect("read in time")
            .expect("read")
        {
            Read::Data(bytes) => got.extend(bytes),
            Read::Exited(code) => panic!("exited early with {code:?}"),
        }
    }
    assert!(list(&host).await.expect("list").iter().any(|l| l.id == id));
    assert!(matches!(
        pipe.status().await.expect("status"),
        Status::Alive { .. }
    ));

    // Another client attaches from the start and sees the same bytes.
    let other = Detached::attach(host.clone(), &id, 0).expect("attach");
    match timeout(Duration::from_secs(10), other.read())
        .await
        .expect("read in time")
        .expect("read")
    {
        Read::Data(bytes) => assert!(b"hello\n".starts_with(&bytes) || bytes.starts_with(b"hello")),
        Read::Exited(code) => panic!("exited early with {code:?}"),
    }

    pipe.stop().await.expect("stop");
    loop {
        match timeout(Duration::from_secs(10), pipe.read())
            .await
            .expect("read in time")
            .expect("read")
        {
            Read::Exited(_) => break,
            Read::Data(_) => {}
        }
    }
    pipe.remove().await.expect("remove");
}

#[tokio::test]
async fn exec_feeds_large_input_to_a_script_that_writes_as_it_reads() {
    // More than a pipe holds, both ways: input must be fed while output is drained.
    let input = vec![b'x'; 1 << 20];
    let out = timeout(Duration::from_secs(20), Host::local().exec("cat", &input))
        .await
        .expect("exec in time")
        .expect("exec");
    assert_eq!(out.stdout.len(), input.len());
    assert_eq!(out.code, Some(0));
}

/// Kills a detached session's harness and its wrapper without either
/// recording an exit, as a reboot does.
async fn kill_like_a_reboot(host: &Host, id: &str) {
    let d = format!("\"$HOME\"/.acc/s/{id}");
    host.exec(
        &format!(
            "p=$(cat {d}/pid); w=$(ps -o ppid= -p \"$p\" | tr -d ' '); kill -KILL \"$w\" \"$p\"; sleep 0.2"
        ),
        b"",
    )
    .await
    .expect("kill");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revives_an_interrupted_session_under_the_same_id() {
    use acc_core::harness::{Harness, Launcher};
    use acc_ssh::{Session, SessionSpec};

    let host = Arc::new(Host::local());
    let id = unique("revive");
    // `cat` stands in for Claude: it echoes what the session writes.
    let launcher = Launcher {
        prefix: vec!["sh".into(), "-c".into(), "exec cat".into(), "x".into()],
        program: None,
        args: vec![],
    };
    let launch = launcher.wrap(Harness::Claude.launch(None));
    let mut spec = SessionSpec::new(&id, Harness::Claude, "/tmp", launch.clone(), 7);
    spec.launcher = Some(launcher);
    spec.title = Some("Before the reboot".into());
    let pipe = Detached::launch(host.clone(), &id, &launch, "/tmp", Some(&spec.to_json()))
        .await
        .expect("launch");
    pipe.write(b"{\"type\":\"before\"}\n").await.expect("write");
    while pipe.status().await.expect("status").size() < 18 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    kill_like_a_reboot(&host, &id).await;
    let listed = list(&host).await.expect("list");
    let me = listed.iter().find(|l| l.id == id).expect("listed");
    assert_eq!(me.status, Status::Interrupted { size: 18 });

    // The harness never reported its session id: nothing to resume.
    assert!(matches!(
        Session::revive(host.clone(), &id, "t").await,
        Err(Error::NotResumable(_))
    ));

    spec.native_id = Some("abc".into());
    host.exec(
        &acc_core::detached::SessionDir::new(&id)
            .expect("id")
            .write_spec_script(&spec.to_json()),
        b"",
    )
    .await
    .expect("spec");
    let revived = Session::revive(host.clone(), &id, "t").await.expect("revive");
    assert_eq!(revived.pipe().offset(), 18, "reads only the new run");
    assert!(matches!(
        revived.pipe().status().await.expect("status"),
        Status::Alive { .. }
    ));
    let listed = list(&host).await.expect("list");
    let now = listed
        .iter()
        .find(|l| l.id == id)
        .and_then(|l| l.spec_json.as_deref())
        .and_then(SessionSpec::from_json)
        .expect("spec");
    assert_eq!(
        (now.created_ms, now.title.as_deref()),
        (7, Some("Before the reboot"))
    );
    assert!(
        now.launch.args.windows(2).any(|w| w == ["--resume", "abc"]),
        "{:?}",
        now.launch.args
    );
    assert!(
        now.launch.args.starts_with(&["-c".into(), "exec cat".into()]),
        "the launcher is kept"
    );

    // Running again: not revived twice.
    assert!(matches!(
        Session::revive(host.clone(), &id, "t").await,
        Err(Error::Remote { .. })
    ));

    revived.pipe().stop().await.expect("stop");
    while !matches!(
        revived.pipe().status().await.expect("status"),
        Status::Exited { .. }
    ) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    revived.pipe().remove().await.expect("remove");
}

/// `cargo test` sets `CARGO_MANIFEST_DIR` for this process: a variable outside the login
/// set, so it stands in for a caller's credential.
#[tokio::test]
async fn a_named_variable_reaches_the_script_and_an_unnamed_one_does_not() {
    let script = r#"printf %s "${CARGO_MANIFEST_DIR-unset}""#;
    let plain = Host::local().exec(script, b"").await.expect("exec");
    assert_eq!(plain.stdout_str(), "unset");

    let keeping = Host::local_keeping(["CARGO_MANIFEST_DIR", "NOT_SET_ANYWHERE"]);
    let out = keeping.exec(script, b"").await.expect("exec");
    assert_eq!(out.stdout_str(), env!("CARGO_MANIFEST_DIR"));
    let missing = keeping
        .exec(r#"printf %s "${NOT_SET_ANYWHERE-unset}""#, b"")
        .await
        .expect("exec");
    assert_eq!(missing.stdout_str(), "unset");

    // A stream gets the same environment as a one-shot script.
    let mut stream = keeping.open(script).await.expect("open");
    let mut seen = Vec::new();
    loop {
        match timeout(Duration::from_secs(10), stream.recv())
            .await
            .expect("recv in time")
        {
            StreamMsg::Stdout(bytes) => seen.extend(bytes),
            StreamMsg::Stderr(_) => {}
            _ => break,
        }
    }
    assert_eq!(String::from_utf8_lossy(&seen), env!("CARGO_MANIFEST_DIR"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launches_a_full_request_with_a_private_mcp_config() {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    use acc_core::harness::{Harness, Launcher};
    use acc_core::session::SessionMcpServer;
    use acc_ssh::{LaunchRequest, Session, SessionSpec};

    let host = Arc::new(Host::local());
    let id = unique("request");
    let out = std::env::temp_dir().join(format!("acc-request-{}", std::process::id()));
    std::fs::create_dir_all(&out).expect("mkdir");
    // Stands in for Claude: records its arguments and the MCP config it was
    // pointed at, then echoes what the session writes.
    let script = format!(
        "printf '%s\\n' \"$@\" >{o}/args; for a; do case $a in --mcp-config=*) cat \"${{a#--mcp-config=}}\" >{o}/seen ;; esac; done; exec cat",
        o = out.display()
    );
    let request = LaunchRequest {
        harness: Some(Harness::Claude),
        cwd: "/tmp".into(),
        permission: Some("plan".into()),
        title: Some("From planui".into()),
        prompt: Some("hello there".into()),
        labels: BTreeMap::from([("ticket".into(), "PLA-1".into())]),
        launcher: Some(Launcher {
            prefix: vec!["sh".into(), "-c".into(), script, "x".into()],
            program: None,
            args: vec![],
        }),
        system_prompt: Some("Be brief.".into()),
        mcp_servers: vec![SessionMcpServer {
            name: "planui".into(),
            url: Some("https://planui.example/mcp".into()),
            headers: BTreeMap::from([("Authorization".into(), "Bearer s3cret".into())]),
            ..SessionMcpServer::default()
        }],
        ..LaunchRequest::default()
    };
    let s = Session::launch_request(host.clone(), &id, request, "planui")
        .await
        .expect("launch");
    assert_eq!(s.harness(), Harness::Claude);
    assert_eq!(s.sandbox(), None);

    // The prompt went out right after the handshake.
    let log = acc_core::detached::SessionDir::new(&id).expect("id").log_path();
    let mut echoed = String::new();
    for _ in 0..250 {
        echoed = host
            .exec(&format!("cat {log}"), b"")
            .await
            .expect("cat")
            .stdout_str();
        if echoed.contains("hello there") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        echoed.contains("planui-1") && echoed.contains("hello there"),
        "{echoed}"
    );

    let args = std::fs::read_to_string(out.join("args")).expect("args");
    let home = std::env::var("HOME").expect("HOME");
    let config = format!("{home}/.acc/s/{id}/mcp.json");
    assert!(
        args.lines().any(|a| a == format!("--mcp-config={config}")),
        "{args}"
    );
    assert!(
        args.contains("--permission-mode") && args.contains("Be brief."),
        "{args}"
    );
    assert!(!args.contains("s3cret"), "{args}");
    let seen = std::fs::read_to_string(out.join("seen")).expect("seen");
    assert!(seen.contains(r#""type":"http""#), "{seen}");
    assert!(seen.contains(r#""Authorization":"Bearer s3cret""#), "{seen}");
    let mode = std::fs::metadata(&config).expect("mcp.json").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let spec = list(&host)
        .await
        .expect("list")
        .into_iter()
        .find(|l| l.id == id)
        .and_then(|l| l.spec_json)
        .and_then(|j| SessionSpec::from_json(&j))
        .expect("spec");
    assert_eq!(spec.title.as_deref(), Some("From planui"));
    assert_eq!(spec.labels.get("ticket").map(String::as_str), Some("PLA-1"));
    assert_eq!(spec.mcp_servers.len(), 1);

    s.pipe().stop().await.expect("stop");
    while !matches!(s.pipe().status().await.expect("status"), Status::Exited { .. }) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    s.pipe().remove().await.expect("remove");
    let _ = std::fs::remove_dir_all(&out);

    // What the core refuses never runs.
    let bad = LaunchRequest {
        harness: Some(Harness::Pi),
        cwd: "/tmp".into(),
        mcp_servers: vec![SessionMcpServer {
            name: "planui".into(),
            url: Some("https://planui.example/mcp".into()),
            ..SessionMcpServer::default()
        }],
        ..LaunchRequest::default()
    };
    assert!(matches!(
        Session::launch_request(host.clone(), &unique("bad"), bad, "t").await,
        Err(Error::Driver(_))
    ));
    let no_sandbox = LaunchRequest {
        harness: Some(Harness::Claude),
        cwd: "/tmp".into(),
        require_sandbox: true,
        ..LaunchRequest::default()
    };
    assert!(matches!(
        Session::launch_request(host, &unique("bad"), no_sandbox, "t").await,
        Err(Error::Request(_))
    ));
}

#[tokio::test]
async fn a_refused_sandbox_is_its_own_error() {
    let host = Arc::new(Host::local());
    let exec = acc_core::exec::Exec::new(
        "echo 'B none bwrap not found'; echo 'sandbox required but not applied: bwrap not found' >&2; exit 7"
            .into(),
    );
    match Detached::launch_exec(host.clone(), &unique("nosbx"), &exec).await {
        Err(Error::SandboxUnavailable(reason)) => assert_eq!(reason, "bwrap not found"),
        other => panic!("{other:?}"),
    }
    let support = host.probe_sandbox().await.expect("probe");
    assert!(!support.os.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn records_the_native_id_and_replays_history_without_replying() {
    use acc_core::Event;
    use acc_core::harness::{Harness, Launcher};
    use acc_ssh::{LaunchRequest, Session, SessionConfig, SessionSpec};

    let host = Arc::new(Host::local());
    let id = unique("record");
    let input = std::env::temp_dir().join(format!("acc-record-{}", std::process::id()));
    // Stands in for Claude: reports its session, asks something the driver
    // answers by itself, and keeps what the session writes in `input`.
    let script = format!(
        "printf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"abc\",\"model\":\"m1\"}}' \
         '{{\"type\":\"control_request\",\"request_id\":\"h1\",\"request\":{{\"subtype\":\"hook_callback\"}}}}'; \
         exec cat >{}",
        input.display()
    );
    let request = LaunchRequest {
        harness: Some(Harness::Claude),
        cwd: "/tmp".into(),
        launcher: Some(Launcher {
            prefix: vec!["sh".into(), "-c".into(), script, "x".into()],
            program: None,
            args: vec![],
        }),
        ..LaunchRequest::default()
    };
    let s = Session::launch_request(host.clone(), &id, request, "t")
        .await
        .expect("launch");
    let spec = || async {
        list(&host)
            .await
            .expect("list")
            .into_iter()
            .find(|l| l.id == id)
            .and_then(|l| l.spec_json)
            .and_then(|j| SessionSpec::from_json(&j))
            .expect("spec")
    };
    let replies = || {
        std::fs::read_to_string(&input)
            .unwrap_or_default()
            .matches("\"h1\"")
            .count()
    };

    // Live, the driver answers the request, and spec.json learns the session.
    let mut started = false;
    while !started || replies() == 0 {
        let events = timeout(Duration::from_secs(10), s.next_events())
            .await
            .unwrap_or_else(|_| Ok(Vec::new()))
            .expect("events");
        started |= events.iter().any(|e| matches!(e, Event::SessionStarted { .. }));
    }
    let now = spec().await;
    assert_eq!(
        (now.native_id.as_deref(), now.model.as_deref()),
        (Some("abc"), Some("m1"))
    );
    assert_eq!(replies(), 1);

    // Rejoining replays the same request; it was answered, so it isn't again.
    let other =
        Session::attach(host.clone(), &id, SessionConfig::new(Harness::Claude, "/tmp"), 0).expect("attach");
    let end = s.pipe().offset();
    for _ in 0..20 {
        if other.pipe().offset() >= end {
            break;
        }
        // The last chunk may bring no events; the read then waits for more.
        let _ = timeout(Duration::from_millis(500), other.next_events()).await;
    }
    assert_eq!(other.pipe().offset(), end);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(replies(), 1, "history is not answered again");
    assert_eq!(other.native_id().as_deref(), Some("abc"));

    // What was recorded is enough to revive it.
    kill_like_a_reboot(&host, &id).await;
    let revived = Session::revive(host.clone(), &id, "t").await.expect("revive");
    revived.pipe().stop().await.expect("stop");
    while !matches!(
        revived.pipe().status().await.expect("status"),
        Status::Exited { .. }
    ) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    revived.pipe().remove().await.expect("remove");
    let _ = std::fs::remove_file(&input);
}
