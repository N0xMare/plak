//! A host newer than the command sends what it cannot read: the command says
//! so while it waits, and never prints older text as the answer. A host older
//! than the command cannot tell how a prompt ended: the command says that. A
//! host that has not finished a new session is not one that refused it. The
//! command also says why a prompt has not started.
#![allow(clippy::unwrap_used, reason = "integration tests")]
use std::process::Stdio;

use futures_util::{SinkExt as _, StreamExt as _};
use plakd_wire_types::notice_remedy::AccountTarget;
use plakd_wire_types::views::transcript::{NoticeScope, TranscriptRow};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

const SESSION: &str = "bdb27178-12fc-48f7-8591-b497b758825a";
const WARNING: &str = "may need an update";

struct Host(WebSocketStream<TcpStream>);

impl Host {
    async fn send(&mut self, frame: Value) {
        self.0.send(Message::text(frame.to_string())).await.unwrap();
    }

    async fn answer(&mut self, op: &str, answer: Value) {
        let message = self.0.next().await.unwrap().unwrap();
        let request: Value = serde_json::from_slice(&message.into_data()).unwrap();
        assert_eq!(request["op"]["op"], op);
        self.send(json!({"frame":"response","id":request["id"],"outcome":{"ok":answer}}))
            .await;
    }

    async fn event(&mut self, kind: &str, body: Value) {
        self.send(
            json!({"frame":"event","attachment":1,"seq":1,"class":"state","blobs":[],
            "observation":{"kind":kind,"body":body}}),
        )
        .await;
    }

    /// Takes a connection and attaches a busy session whose rows hold only
    /// an earlier turn.
    async fn attach(listener: &TcpListener, lookup: bool, caps: Value) -> Self {
        let mut host = Self::attach_with(listener, lookup, caps, None).await;
        host.event("set_busy", json!(true)).await;
        host
    }

    /// The same without the word on whether it is busy, and with `last` as the
    /// last row.
    async fn attach_with(
        listener: &TcpListener,
        lookup: bool,
        caps: Value,
        last: Option<Value>,
    ) -> Self {
        let (socket, _) = listener.accept().await.unwrap();
        let mut host = Self(tokio_tungstenite::accept_async(socket).await.unwrap());
        host.0.next().await.unwrap().unwrap();
        host.send(
            json!({"frame":"welcome","proto":14,"binary_id":"new","extension":null,
            "host_generation":1,"state_key":"k","caps":caps}),
        )
        .await;
        if lookup {
            let row = json!({"session":SESSION,"node":{"tree_id":"t","agent_id":"t"},
                "workspace":"/work","runner":{"name":"runner","runner_id":"machine"},
                "runner_status":{"status":"unknown"},"attention":[],"cost_root":{"status":"unknown"},
                "cost_tree":{"cost":{"status":"unknown"},"complete":false},"activity_seq":1,
                "archived":false,"superseded_by":null,"differences":[],"created_at":1,"updated_at":2,
                "residency":"dormant","activity":"idle","environment":"host",
                "live_work":plakd_wire_types::v14::LiveWork::default()});
            host.answer("session_lookup", json!({"answer":"sessions","rows":[row]}))
                .await;
        }
        let mode = json!({"mode":"first_page"});
        let attached = json!({"answer":"attached","attachment":1,"transcript":mode});
        host.answer("attach", attached).await;
        let mut rows = vec![
            json!({"kind":"user","text":"old prompt"}),
            json!({"kind":"assistant","text":"old answer"}),
        ];
        rows.extend(last);
        host.rows(1, 1, rows).await;
        host
    }

    /// Shows only `rows`, the first at `anchor`.
    async fn rows(&mut self, revision: u64, anchor: u64, rows: Vec<Value>) {
        let items = (anchor..).zip(rows).map(
            |(anchor, row)| json!({"key":{"anchor":anchor,"lane":"runtime","ordinal":0},"row":row}),
        );
        let items: Vec<_> = items.collect();
        self.send(
            json!({"frame":"snapshot","attachment":1,"scope":"root","part":0,"last":true,
            "revision":{"host_generation":1,"revision":revision,"token":"k"},"live_rows":[],
            "has_older":false,"older_rows":0,"older_bytes":0,"items":items}),
        )
        .await;
    }
}

#[tokio::test]
async fn a_turn_whose_last_snapshot_is_unreadable_has_no_answer_and_warns_once() {
    // Without the host's word, the rows held do not show how the turn ended.
    let snapshot = r#"{"frame":"snapshot","attachment":1,"scope":"root","news":1}"#;
    // A message cut off before its name may have been the snapshot.
    let cut_off = r#"{"fram"#;
    for (unreadable, end_told, outcome, exit) in [
        (snapshot, true, "completed", 0),
        (snapshot, false, "unresolved", 1),
        (cut_off, true, "completed", 0),
        (cut_off, false, "unresolved", 1),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = std::env::temp_dir().join(format!("{}.toml", uuid::Uuid::new_v4()));
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::fs::write(&config, format!("default='h'\n[hosts.h]\nurl='{url}'\n")).unwrap();
        let mut plak = tokio::process::Command::new(env!("CARGO_BIN_EXE_plak"))
            .env("PLAK_CONFIG", &config)
            .args(["wait", SESSION, "--json", "--timeout", "20s"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // The command follows the session over a dropped connection.
        drop(Host::attach(&listener, true, json!([])).await);
        let mut host = Host::attach(&listener, false, json!([])).await;
        host.0.send(Message::text(unreadable)).await.unwrap();
        host.send(json!({"frame":"news"})).await;
        // It says so before the turn ends: that message may be unreadable too.
        let mut errors = BufReader::new(plak.stderr.take().unwrap());
        let mut stderr = String::new();
        errors.read_line(&mut stderr).await.unwrap();
        assert!(stderr.contains(WARNING), "{stderr}");
        if end_told {
            let end = json!({"turn_id":"t1","phase":"completed"});
            host.event("turn_lifecycle", end).await;
        }
        host.event("set_busy", json!(false)).await;

        let output = plak.wait_with_output().await.unwrap();
        errors.read_to_string(&mut stderr).await.unwrap();
        std::fs::remove_file(&config).unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let result = stdout.lines().next().unwrap();
        let result: Value = serde_json::from_str(result).unwrap();
        assert_eq!(output.status.code(), Some(exit), "{stderr}");
        assert_eq!(result["outcome"], outcome);
        assert!(!stdout.contains("old answer"), "{stdout}");
        assert_eq!(result["text"], Value::Null);
        assert!(result["answer_error"].is_string(), "{result}");
        assert_eq!(stderr.matches(WARNING).count(), 1, "{stderr}");
        assert!(stderr.contains(&format!("plak log {SESSION}")), "{stderr}");
    }
}

/// Also when the host is replaced by an older one while the command waits. A
/// lost connection is something else, and is not what it says.
#[tokio::test]
async fn an_older_host_is_named_as_the_reason_that_an_outcome_is_unknown() {
    for (replaced, json, detach) in [
        (false, true, false),
        (false, true, true),
        (false, false, false),
        (true, true, false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = std::env::temp_dir().join(format!("{}.toml", uuid::Uuid::new_v4()));
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::fs::write(&config, format!("default='h'\n[hosts.h]\nurl='{url}'\n")).unwrap();
        let mut plak = tokio::process::Command::new(env!("CARGO_BIN_EXE_plak"));
        plak.env("PLAK_CONFIG", &config)
            .args(["send", SESSION, "go on", "--queue", "--timeout", "20s"])
            .args(json.then_some("--json"))
            .args(detach.then_some("--detach"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let plak = plak.spawn().unwrap();
        let caps = if replaced {
            json!(["row_origins"])
        } else {
            json!([])
        };
        let mut host = Host::attach(&listener, true, caps).await;
        let accepted = json!({"answer":"accepted","duplicate":false});
        host.answer("intent", accepted).await;
        if replaced {
            drop(host);
            host = Host::attach(&listener, false, json!([])).await;
        }

        let output = plak.wait_with_output().await.unwrap();
        drop(host);
        std::fs::remove_file(&config).unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        let said = "the prompt was delivered, but its outcome is unknown: this host is too old \
            to tell what became of it, and updating the host fixes that; do not resend it";
        assert_eq!(output.status.code(), Some(7), "{stderr}");
        assert!(stderr.contains(said), "{stderr}");
        if json {
            let lines: Vec<Value> = (stdout.lines())
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let [result, error] = &lines[..] else {
                panic!("{stdout}");
            };
            assert_eq!(result["type"], "result");
            assert_eq!(result["outcome"], "unknown");
            assert_eq!(
                (&error["type"], &error["exit"]),
                (&json!("error"), &json!(7))
            );
            assert_eq!(error["message"], said);
        } else {
            assert_eq!(stdout, "");
        }
    }
}

/// Runs `plak` with `args` against `host`, the listener's one connection, and
/// returns its exit code, stdout and stderr.
async fn plak(
    listener: &TcpListener,
    args: &[&str],
    host: impl Future<Output = ()>,
) -> (Option<i32>, String, String) {
    use std::os::unix::fs::OpenOptionsExt as _;
    let config = std::env::temp_dir().join(format!("{}.toml", uuid::Uuid::new_v4()));
    let owner = config.with_extension("owner");
    let mut file = std::fs::OpenOptions::new();
    let mut file = file.write(true).create_new(true).mode(0o600).open(&owner);
    std::io::Write::write_all(file.as_mut().unwrap(), b"owner-fixture").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let text = format!(
        "default='h'\n[hosts.h]\nurl='{url}'\nadmin_file='{}'\n",
        owner.display()
    );
    std::fs::write(&config, text).unwrap();
    let mut plak = tokio::process::Command::new(env!("CARGO_BIN_EXE_plak"));
    plak.env("PLAK_CONFIG", &config)
        .args(args)
        .kill_on_drop(true);
    let mut output = std::pin::pin!(plak.output());
    // A command that ends early leaves the host waiting.
    let output = tokio::select! {
        output = &mut output => output,
        () = host => output.await,
    };
    let output = output.unwrap();
    std::fs::remove_file(&config).unwrap();
    std::fs::remove_file(&owner).unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        output.status.code(),
        text(output.stdout),
        text(output.stderr),
    )
}

#[tokio::test]
async fn an_unfinished_fork_warns_against_another() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = async {
        let mut host = Host::attach(&listener, true, json!([])).await;
        let message = host.0.next().await.unwrap().unwrap();
        let request: Value = serde_json::from_slice(&message.into_data()).unwrap();
        assert_eq!(request["op"]["intent"]["kind"], "fork_session", "{request}");
        let detail = plakd_wire_types::wire::OUTCOME_UNKNOWN;
        host.send(
            json!({"frame": "response", "id": request["id"], "outcome": {
            "refused": {"refusal": "session_unavailable", "detail": detail}}}),
        )
        .await;
        while let Some(Ok(_)) = host.0.next().await {}
    };
    let (exit, stdout, stderr) = plak(&listener, &["fork", SESSION], host).await;
    assert_eq!((exit, stdout.as_str()), (Some(7), ""), "{stderr}");
    assert!(stderr.contains("another fork would make a second session"));
}

const DOCUMENT: &str = r#"{"format":"plak-session-export","version":16,"kind":"portable_session"}"#;

/// Takes one import of [`DOCUMENT`] and answers it.
async fn answer_import(listener: &TcpListener, status: u16, answer: &str) {
    use tokio::io::AsyncWriteExt as _;
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    while !request.ends_with(DOCUMENT.as_bytes()) {
        assert!(socket.read_buf(&mut request).await.unwrap() > 0);
    }
    assert!(request.starts_with(b"POST /admin/import "));
    let length = answer.len();
    let head = format!("HTTP/1.1 {status} -\r\nConnection: close\r\nContent-Length: {length}");
    let answer = format!("{head}\r\n\r\n{answer}");
    socket.write_all(answer.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn a_pending_import_may_exist_already_and_is_not_to_be_sent_again() {
    let document = std::env::temp_dir().join(format!("{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&document, DOCUMENT).unwrap();
    for json in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = answer_import(&listener, 202, r#"{"kind":"pending","tree_id":"tree-1"}"#);
        let mut args = vec!["import", document.to_str().unwrap()];
        args.extend(json.then_some("--json"));
        let (exit, stdout, stderr) = plak(&listener, &args, host).await;
        assert_eq!(exit, Some(7), "{stderr}");
        let pending = json!({"type": "pending", "tree_id": "tree-1"});
        let object = json.then(|| format!("{pending}\n"));
        assert_eq!(stdout, object.unwrap_or_default());
        assert!(
            stderr.contains("may exist already (tree tree-1)"),
            "{stderr}"
        );
        assert!(stderr.contains("do not import it again"), "{stderr}");
    }
    std::fs::remove_file(&document).unwrap();
}

/// Of three sessions one is pending, with a title and archived; the last is
/// created, or refused after the pending one was sent.
#[tokio::test]
async fn a_batch_with_a_pending_import_reports_every_session_and_is_not_to_be_run_again() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    let entry = |id: &str, title: Option<&str>| {
        std::fs::write(root.join(format!("sessions/{id}.json")), DOCUMENT).unwrap();
        json!({"id": id, "archived": title.is_some(), "title": title,
            "sha256": "4899ca7147f0e6d9011790d1583a6932561cd1fa3518434c2409fe852a5995cc"})
    };
    let sessions = [entry("a", None), entry("b", Some("mine")), entry("c", None)];
    let manifest = json!({"version": 1, "exported_at": 1, "host_url": "https://source.invalid",
        "settings_present": false, "settings_etag": "\"1\"",
        "settings_sha256": "74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b",
        "sessions": sessions, "skipped_busy": []});
    std::fs::write(root.join("manifest.json"), manifest.to_string()).unwrap();
    std::fs::write(root.join("settings.json"), "null").unwrap();
    let created = r#"{"kind":"created","session":"new","tree_id":"tree"}"#;
    for (last, json) in [(200, false), (200, true), (409, true)] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = async {
            answer_import(&listener, 200, created).await;
            answer_import(&listener, 202, r#"{"kind":"pending","tree_id":"tree-b"}"#).await;
            answer_import(&listener, last, created).await;
        };
        let mut args = vec!["import-all", root.to_str().unwrap()];
        args.extend(json.then_some("--json"));
        let (exit, stdout, stderr) = plak(&listener, &args, host).await;
        assert_eq!(exit, Some(7), "{stderr}");
        for said in [
            "b: the session may exist already (tree tree-b)",
            "do not run import-all again",
            "plak ls --json shows its tree_id",
            "its title and archived state were not restored",
        ] {
            assert_eq!(stderr.matches(said).count(), 1, "{said}: {stderr}");
        }
        if json {
            let report: Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
            let results = report["results"].as_array().unwrap();
            let kinds: Vec<_> = results.iter().map(|result| &result["kind"]).collect();
            let all = ["created", "pending", "created"];
            assert_eq!(kinds, all[..if last == 200 { 3 } else { 2 }]);
            assert_eq!(results[1]["tree_id"], "tree-b");
            assert_eq!(results[1]["metadata_pending"], true);
        } else {
            assert_eq!(stdout.lines().count(), 4, "{stdout}");
        }
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// The row of a prompt that waits for a sign-in.
fn waits() -> Value {
    let login = Some(AccountTarget::Claude);
    let row = TranscriptRow::prompt_waiting("claude needs a sign-in", login);
    serde_json::to_value(row).unwrap()
}

/// A session whose prompt waits reads as not busy, and its last turn is an
/// earlier one: `wait` says why at once, also when it is to be quiet, and
/// follows the prompt. Its turn may fail before the prompt has a row.
#[tokio::test]
async fn a_wait_that_finds_a_prompt_not_started_tells_why_once_and_follows_it() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = async {
        let mut host = Host::attach_with(&listener, true, json!([]), Some(waits())).await;
        host.event("set_busy", json!(false)).await;
        host.rows(2, 3, vec![waits()]).await;
        let start = json!({"turn_id":"t2","phase":"admitted"});
        host.event("turn_lifecycle", start).await;
        host.event("set_busy", json!(true)).await;
        let row = TranscriptRow::error(NoticeScope::Turn, "agent turn failed");
        host.rows(3, 3, vec![serde_json::to_value(row).unwrap()])
            .await;
        let end = json!({"turn_id":"t2","phase":"failed"});
        host.event("turn_lifecycle", end).await;
        host.event("set_busy", json!(false)).await;
        while let Some(Ok(_)) = host.0.next().await {}
    };
    let args = ["wait", SESSION, "--json", "--quiet", "--timeout", "20s"];
    let (exit, stdout, stderr) = plak(&listener, &args, host).await;
    assert_eq!(exit, Some(1), "{stdout}{stderr}");
    let mut lines = (stdout.lines()).map(|line| serde_json::from_str::<Value>(line).unwrap());
    let result = lines.find(|line| line["type"] == "result").unwrap();
    assert_eq!(result["outcome"], "failed", "{stdout}");
    assert_eq!(result["text"], Value::Null, "{stdout}");
    let said = format!(
        "plak: prompt has not started: claude needs a sign-in; plak keeps retrying; try: a sign-in from \
         the app, or plak-gateway login claude on the gateway's machine and then plak interrupt \
         {SESSION} and the prompt again"
    );
    assert_eq!(stderr.matches(&said).count(), 1, "{stderr}");
}

/// `--detach` waits for the turn to be admitted, so it says what keeps it.
#[tokio::test]
async fn a_detached_prompt_that_has_not_started_is_told_with_its_reason() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = async {
        let mut host = Host::attach_with(&listener, true, json!(["row_origins"]), None).await;
        host.event("set_busy", json!(false)).await;
        let accepted = json!({"answer":"accepted","duplicate":false});
        host.answer("intent", accepted).await;
        host.rows(2, 3, vec![waits()]).await;
        while let Some(Ok(_)) = host.0.next().await {}
    };
    let args = ["send", SESSION, "go on", "--detach", "--quiet"];
    let args = [&args[..], &["--timeout", "1500ms"]].concat();
    let (_, _, stderr) = plak(&listener, &args, host).await;
    let reason = "prompt has not started: claude needs a sign-in";
    assert_eq!(stderr.matches(reason).count(), 1, "{stderr}");
    assert!(stderr.contains("timed out"), "{stderr}");
}

/// The tool has no stderr that anybody reads, so its result says why.
#[tokio::test]
async fn the_wait_tool_says_that_a_prompt_has_not_started_and_why() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = std::env::temp_dir().join(format!("{}.toml", uuid::Uuid::new_v4()));
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::fs::write(&config, format!("default='h'\n[hosts.h]\nurl='{url}'\n")).unwrap();
    let mut plak = tokio::process::Command::new(env!("CARGO_BIN_EXE_plak"))
        .env("PLAK_CONFIG", &config)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let arguments = json!({"session": SESSION, "timeout_seconds": 1});
    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"plak_wait","arguments":arguments}});
    let mut stdin = plak.stdin.take().unwrap();
    stdin
        .write_all(format!("{call}\n").as_bytes())
        .await
        .unwrap();
    drop(stdin);
    let mut host = Host::attach_with(&listener, true, json!([]), Some(waits())).await;
    host.event("set_busy", json!(false)).await;
    let output = plak.wait_with_output().await.unwrap();
    drop(host);
    std::fs::remove_file(&config).unwrap();
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    let text = answer["result"]["content"][0]["text"].as_str().unwrap();
    let result: Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["state"], "running", "{result}");
    let said = result["waiting"].as_str().unwrap();
    let reason = "prompt has not started: claude needs a sign-in";
    assert!(said.starts_with(reason), "{result}");
}
