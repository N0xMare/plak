//! A host newer than the command sends what it cannot read: the command says
//! so while it waits, and never prints older text as the answer. A host older
//! than the command cannot tell how a prompt ended: the command says that.
#![allow(clippy::unwrap_used, reason = "integration tests")]
use std::process::Stdio;

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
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
        let row = |anchor: u64, row: Value| json!({"key":{"anchor":anchor,"lane":"runtime","ordinal":0},"row":row});
        host.send(
            json!({"frame":"snapshot","attachment":1,"scope":"root","part":0,"last":true,
            "revision":{"host_generation":1,"revision":1,"token":"k"},"live_rows":[],
            "has_older":false,"older_rows":0,"older_bytes":0,
            "items":[row(1, json!({"kind":"user","text":"old prompt"})),
                row(2, json!({"kind":"assistant","text":"old answer"}))]}),
        )
        .await;
        host.event("set_busy", json!(true)).await;
        host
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
