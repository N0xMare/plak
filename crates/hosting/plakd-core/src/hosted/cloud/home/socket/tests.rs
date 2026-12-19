#![allow(clippy::unwrap_used, reason = "unit tests")]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use plakd_wire_types::HostedSettings;
use plakd_wire_types::views::transcript::{Lane, RowKey};
use rusqlite::Connection as Sqlite;
use serde_json::{Value, json};

use super::super::wire::GatewayAccount;
use super::super::{
    CloseNode, DirectoryProjection, Home, IngressIdentity, NewSession, PairingChange, PairingProof,
    RunnerPin, SessionCreation, SessionStop, StagedImageInput, StopSession, SubmitSession,
};
use super::{
    ForkRequest, HomeBinding, HomeHost, HomeSockets, NodeRequest, Noted, ProcessStop, Submitted,
};
use crate::hosted::cloud::Stream;
use crate::hosted::cloud::line::QueueEdit;
use crate::hosted::cloud::line::actor::LocalFuture;
use crate::hosted::cloud::sql::{Database, NativeDatabase, Sql as _};
use crate::hosted::cloud::{Error, Result};

const NOW: i64 = 1_800_000_000_000;

/// One socket whose attachment crosses as JSON text, as on the platform.
struct Host {
    database: NativeDatabase,
    now: Cell<i64>,
    attachment: RefCell<Option<String>>,
    buffered: Cell<Option<u64>>,
    /// Each send's frames as sent, one batch per send.
    sent: RefCell<Vec<Vec<String>>>,
    closed: RefCell<Option<(u16, String)>>,
    changed: RefCell<Vec<String>>,
    presence: BTreeMap<String, bool>,
    /// The root turn each read answers, the last one repeating.
    root_turns: RefCell<Vec<Option<String>>>,
    /// Whether a queue edit applies, or none when the line refuses it.
    edit_applies: Cell<Option<bool>>,
    edits: RefCell<Vec<(String, QueueEdit)>>,
    /// Each Tree request as `kind` and its JSON, answered with `tree_receipt`.
    tree_requests: RefCell<Vec<(String, Value)>>,
    tree_receipt: RefCell<Value>,
    process_stops: RefCell<Vec<Value>>,
    stop_reply: RefCell<String>,
    released: RefCell<Vec<String>>,
    /// The receipt each submission is answered with.
    receipt: RefCell<Value>,
    submitted: RefCell<Vec<(SubmitSession, Vec<StagedImageInput>)>>,
    /// Each Tree or Line read, as its operation and arguments.
    object_reads: RefCell<Vec<(String, Value)>>,
    /// What each operation answers in turn, the last one repeating; an
    /// operation without one fails.
    object_answers: RefCell<BTreeMap<String, Vec<Option<Value>>>>,
    /// The operations that fail: platform calls by name, Tree requests by
    /// kind.
    fails: RefCell<Vec<&'static str>>,
    /// Each alarm deadline asked for.
    armed: RefCell<Vec<i64>>,
}

impl HomeHost for Host {
    type Database = NativeDatabase;
    type Socket = ();

    fn database(&self) -> &NativeDatabase {
        &self.database
    }

    fn now_ms(&self) -> i64 {
        self.now.get()
    }

    fn attachment(&self, (): &()) -> Result<Option<String>> {
        self.fail("attachment")?;
        Ok(self.attachment.borrow().clone())
    }

    fn save(&self, (): &(), connection: &str) -> Result<()> {
        self.fail("save")?;
        *self.attachment.borrow_mut() = Some(connection.to_owned());
        Ok(())
    }

    fn buffered(&self, (): &()) -> Result<Option<u64>> {
        self.fail("buffered")?;
        Ok(self.buffered.get())
    }

    fn send(&self, (): &(), frames: &[String]) -> Result<()> {
        self.fail("send")?;
        self.sent.borrow_mut().push(frames.to_vec());
        Ok(())
    }

    fn close(&self, (): &(), code: u16, reason: &str) -> Result<()> {
        self.fail("close")?;
        *self.closed.borrow_mut() = Some((code, reason.to_owned()));
        self.buffered.set(None);
        Ok(())
    }

    fn root_turn<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async {
            let mut turns = self.root_turns.borrow_mut();
            Ok(if turns.len() > 1 {
                turns.remove(0)
            } else {
                turns.first().cloned().flatten()
            })
        })
    }

    fn edit_queue<'a>(
        &'a self,
        line: &'a str,
        edit: &'a QueueEdit,
    ) -> LocalFuture<'a, Result<Option<bool>>> {
        Box::pin(async move {
            self.edits
                .borrow_mut()
                .push((line.to_owned(), edit.clone()));
            Ok(self.edit_applies.get())
        })
    }

    fn sleep(&self, ms: u32) -> LocalFuture<'_, ()> {
        self.now.set(self.now.get() + i64::from(ms));
        Box::pin(async {})
    }

    fn topology<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async move { self.object_read("topology", json!([tree])) })
    }

    fn wire_attach<'a>(
        &'a self,
        tree: &'a str,
        agent: &'a str,
        read: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        let read: Value = serde_json::from_str(read).unwrap();
        Box::pin(async move { self.object_read("wire_attach", json!([tree, agent, read])) })
    }

    fn call_target<'a>(
        &'a self,
        tree: &'a str,
        agent: Option<&'a str>,
        call: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async move { self.object_read("call_target", json!([tree, agent, call])) })
    }

    fn call_detail<'a>(
        &'a self,
        line: &'a str,
        call: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async move { self.object_read("call_detail", json!([line, call])) })
    }

    fn wire_agent<'a>(
        &'a self,
        tree: &'a str,
        agent: &'a str,
        read: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        let read: Value = serde_json::from_str(read).unwrap();
        Box::pin(async move { self.object_read("wire_agent", json!([tree, agent, read])) })
    }

    fn queue<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async move { self.object_read("queue", json!([line])) })
    }

    fn sockets(&self) -> Result<Vec<()>> {
        self.fail("sockets")?;
        Ok(vec![()])
    }

    fn arm(&self, at_ms: i64) -> LocalFuture<'_, Result<()>> {
        self.armed.borrow_mut().push(at_ms);
        Box::pin(async { self.fail("arm") })
    }

    fn fork_source<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async move { self.object_read("fork_source", json!([tree])) })
    }

    fn export_history<'a>(
        &'a self,
        line: &'a str,
        head: &'a str,
    ) -> LocalFuture<'a, Result<String>> {
        Box::pin(async move {
            Ok(self
                .object_read("export_history", json!([line, head]))?
                .unwrap())
        })
    }

    fn compact<'a>(
        &'a self,
        line: &'a str,
        operation: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async move { self.object_read("compact", json!([line, operation])) })
    }

    fn close_for_delete<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<bool>> {
        Box::pin(async move {
            Ok(self
                .object_read("close_for_delete", json!([tree]))?
                .as_deref()
                == Some("true"))
        })
    }

    fn root_line<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let line = self.object_read("root_line", json!([tree]))?;
            Ok(line.map(|line| serde_json::from_str(&line).unwrap()))
        })
    }

    fn deliver_now<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<bool>> {
        Box::pin(async move {
            Ok(self.object_read("deliver_now", json!([line]))?.as_deref() == Some("true"))
        })
    }

    fn forget<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<()>> {
        Box::pin(async move { self.object_read("forget", json!([tree])).map(drop) })
    }
}

impl HomeBinding for Host {
    fn directory_changed(&self, tree: &str) -> Result<()> {
        self.fail("directory_changed")?;
        self.changed.borrow_mut().push(tree.to_owned());
        Ok(())
    }

    fn runner_presence(&self) -> LocalFuture<'_, Result<BTreeMap<String, bool>>> {
        Box::pin(async {
            self.fail("runner_presence")?;
            Ok(self.presence.clone())
        })
    }

    fn option_accounts(&self) -> LocalFuture<'_, Result<Option<Vec<GatewayAccount>>>> {
        Box::pin(async { Ok(None) })
    }

    fn submit_session<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a SubmitSession,
        images: &'a [StagedImageInput],
    ) -> LocalFuture<'a, Result<Submitted>> {
        Box::pin(async move {
            assert_eq!(identity.principal, "ada");
            self.fail("submit_session")?;
            let copy = serde_json::from_value(serde_json::to_value(request)?)?;
            let images = images
                .iter()
                .map(|image| StagedImageInput {
                    name: image.name.clone(),
                    media_type: image.media_type.clone(),
                    bytes: image.bytes.clone(),
                })
                .collect();
            self.submitted.borrow_mut().push((copy, images));
            // The binding answers in the JSON its reservation returns.
            Ok(serde_json::from_value(self.receipt.borrow().clone())?)
        })
    }

    fn new_session<'a>(
        &'a self,
        _: &'a IngressIdentity,
        request: &'a NewSession,
    ) -> LocalFuture<'a, Result<SessionCreation>> {
        Box::pin(async move { self.tree_request("new_session", request) })
    }

    fn stop_session<'a>(
        &'a self,
        _: &'a IngressIdentity,
        request: &'a StopSession,
    ) -> LocalFuture<'a, Result<SessionStop>> {
        Box::pin(async move { self.tree_request("stop_session", request) })
    }

    fn node_request<'a>(
        &'a self,
        _: &'a IngressIdentity,
        kind: NodeRequest,
        request: &'a CloseNode,
    ) -> LocalFuture<'a, Result<SessionStop>> {
        Box::pin(async move { self.tree_request(&format!("{kind:?}"), request) })
    }

    fn stop_processes<'a>(
        &'a self,
        _: &'a IngressIdentity,
        stop: &'a ProcessStop,
    ) -> LocalFuture<'a, Result<String>> {
        Box::pin(async move {
            self.process_stops
                .borrow_mut()
                .push(serde_json::to_value(stop)?);
            Ok(self.stop_reply.borrow().clone())
        })
    }

    fn released(&self, (): &(), tree: &str) -> Result<()> {
        self.fail("released")?;
        self.released.borrow_mut().push(tree.to_owned());
        Ok(())
    }

    fn fork<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a ForkRequest,
    ) -> LocalFuture<'a, Result<SessionCreation>> {
        Box::pin(async move {
            assert_eq!(identity.principal, "ada");
            let created = self.object_read("fork_session", serde_json::to_value(request)?)?;
            Ok(serde_json::from_str(&created.unwrap())?)
        })
    }

    fn release_import<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<()>> {
        Box::pin(async move { self.object_read("release_import", json!([tree])).map(drop) })
    }
}

impl Host {
    fn fail(&self, operation: &str) -> Result<()> {
        if self.fails.borrow().contains(&operation) {
            return Err(Error::Protocol("the platform threw"));
        }
        Ok(())
    }

    fn object_read(&self, operation: &str, arguments: Value) -> Result<Option<String>> {
        self.object_reads
            .borrow_mut()
            .push((operation.to_owned(), arguments));
        let mut answers = self.object_answers.borrow_mut();
        let Some(answers) = answers.get_mut(operation) else {
            return Err(Error::Protocol("the object did not answer"));
        };
        let answer = if answers.len() > 1 {
            answers.remove(0)
        } else {
            answers[0].clone()
        };
        Ok(answer.as_ref().map(Value::to_string))
    }

    fn answer(&self, operation: &str, answer: Option<Value>) {
        self.answers(operation, vec![answer]);
    }

    fn answers(&self, operation: &str, answers: Vec<Option<Value>>) {
        self.object_answers
            .borrow_mut()
            .insert(operation.to_owned(), answers);
    }

    fn reads(&self) -> Vec<String> {
        self.object_reads
            .take()
            .into_iter()
            .map(|(operation, _)| operation)
            .collect()
    }

    fn tree_request<T: serde::de::DeserializeOwned>(
        &self,
        kind: &str,
        request: &impl serde::Serialize,
    ) -> Result<T> {
        let request = serde_json::to_value(request)?;
        self.tree_requests
            .borrow_mut()
            .push((kind.to_owned(), request));
        self.fail(kind)?;
        Ok(serde_json::from_value(self.tree_receipt.borrow().clone())?)
    }
}

fn settings(principals: &[&str]) -> HostedSettings {
    serde_json::from_value(json!({
        "revision": 1, "default_profile": { "root": "coder", "working_set": [] },
        "profiles": {}, "templates": { "coder": {
            "account": "openai-api", "model": "example-model",
            "composition": "direct", "protocol": "auto", "description": "Root",
            "max_tier": "mutate", "tools": [], "spawns": [], "may_adopt": false,
            "delegation": "explicit", "requires_native_mint": false, "show_model": false,
        }}, "prompts": { "variant": "parity" },
        "tools": { "web_search_max_uses": 1, "web_search_allowed_domains": [],
          "web_search_blocked_domains": [], "x_search_allowed_handles": [] },
        "principals": principals, "subagents": false, "max_model_rounds": 1,
        "compaction_enabled": false,
    }))
    .unwrap()
}

/// A Home admitting `ada`, and one socket from `ada` as the binding saves
/// it when it accepts the upgrade, with `extra` fields over it.
fn sockets(extra: Value) -> HomeSockets<Host> {
    let database = NativeDatabase::hosted(Sqlite::open_in_memory().unwrap());
    let home = Home::open(&database, "00000000-0000-4000-8000-000000000001", NOW).unwrap();
    database
        .transaction(|tx| home.bind(tx)?.put_settings(0, &settings(&["ada"])))
        .unwrap();
    let mut state = json!({
        "conn": "c", "principal": "ada", "exp": NOW / 1000 + 600, "helloBy": NOW + 10_000,
        "generation": null, "checked": "1", "ids": [], "next": 1, "node": null, "watch": null,
        "rateAt": NOW, "rate": 60, "outputAt": NOW, "outputBytes": 0,
    });
    state
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let host = Host {
        database,
        now: Cell::new(NOW),
        attachment: RefCell::new(Some(state.to_string())),
        buffered: Cell::new(Some(0)),
        sent: RefCell::new(Vec::new()),
        closed: RefCell::new(None),
        changed: RefCell::new(Vec::new()),
        presence: BTreeMap::from([("away".to_owned(), false)]),
        root_turns: RefCell::new(vec![None]),
        edit_applies: Cell::new(Some(true)),
        edits: RefCell::new(Vec::new()),
        tree_requests: RefCell::new(Vec::new()),
        tree_receipt: RefCell::new(json!({"kind": "settled", "outcome": "accepted"})),
        process_stops: RefCell::new(Vec::new()),
        stop_reply: RefCell::new("accepted".to_owned()),
        released: RefCell::new(Vec::new()),
        receipt: RefCell::new(json!({"kind": "settled", "outcome": "accepted"})),
        submitted: RefCell::new(Vec::new()),
        object_reads: RefCell::new(Vec::new()),
        object_answers: RefCell::new(BTreeMap::new()),
        fails: RefCell::new(Vec::new()),
        armed: RefCell::new(Vec::new()),
    };
    HomeSockets::new(Rc::new(home), host, "build".to_owned())
}

fn saved(sockets: &HomeSockets<Host>) -> Value {
    serde_json::from_str(sockets.host().attachment.borrow().as_deref().unwrap()).unwrap()
}

/// The frames of each send since the last read, one batch per send.
fn sent(sockets: &HomeSockets<Host>) -> Vec<Vec<Value>> {
    let sent = sockets.host().sent.take();
    sent.iter()
        .map(|batch| {
            batch
                .iter()
                .map(|frame| serde_json::from_str(frame).unwrap())
                .collect()
        })
        .collect()
}

/// Each send's frames by their `frame` tag.
fn tags(sent: &[Vec<Value>]) -> Vec<Vec<&str>> {
    sent.iter()
        .map(|batch| {
            batch
                .iter()
                .map(|frame| frame["frame"].as_str().unwrap())
                .collect()
        })
        .collect()
}

/// The one frame of the one send since the last read.
fn reply(sockets: &HomeSockets<Host>) -> Value {
    let sent = sent(sockets);
    let [batch] = &sent[..] else {
        panic!("expected one send: {sent:?}");
    };
    let [frame] = &batch[..] else {
        panic!("expected one frame: {batch:?}");
    };
    frame.clone()
}

/// What nothing was sent reads as.
const NOTHING: Vec<Vec<Value>> = Vec::new();

fn request(id: u64, op: &Value) -> String {
    json!({"frame": "request", "id": id, "op": op}).to_string()
}

#[tokio::test(flavor = "current_thread")]
async fn hello_welcomes_once_and_a_refused_hello_stays_unadmitted() {
    let sockets = sockets(json!({}));
    let hello =
        json!({"frame": "hello", "proto": 14, "binary_id": "client", "caps": []}).to_string();
    sockets.route(&(), &hello, true, false).await.unwrap();
    let welcome = &reply(&sockets);
    assert_eq!(
        (&welcome["frame"], &welcome["proto"], &welcome["binary_id"]),
        (&json!("welcome"), &json!(14), &json!("build"))
    );
    let state = saved(&sockets);
    assert_eq!(state["generation"], welcome["host_generation"].to_string());
    assert!(state.get("helloBy").is_none(), "{state}");
    // Fields Home does not model yet come back unchanged.
    assert_eq!((&state["conn"], &state["rate"]), (&json!("c"), &json!(60)));

    let refused = self::sockets(json!({}));
    refused.route(&(), "{}", true, false).await.unwrap();
    assert_eq!(reply(&refused)["frame"], "refused");
    assert_eq!(*refused.host().closed.borrow(), Some((1008, String::new())));
    // The binding reads an unadmitted connection as `generation === null`.
    let state = saved(&refused);
    assert!(state["generation"].is_null() && state.get("generation").is_some());
}

#[tokio::test(flavor = "current_thread")]
async fn a_late_hello_is_refused_and_closed() {
    let sockets = sockets(json!({}));
    sockets.hello_timeout(&()).unwrap();
    let refused = &reply(&sockets);
    assert_eq!(refused["frame"], "refused");
    assert_eq!(*sockets.host().closed.borrow(), Some((1008, String::new())));
}

#[tokio::test(flavor = "current_thread")]
async fn watch_answers_then_sends_the_first_directory_and_refuses_a_second() {
    let sockets = sockets(json!({"generation": "1", "next": 4}));
    let watch = json!({"op": "watch_sessions", "include_archived": true});
    sockets
        .route(&(), &request(7, &watch), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["directory"]]);
    assert_eq!(
        frames[0][0],
        json!({"frame":"response","id":7,"outcome":{"ok":{"answer":"watching","attachment":4}}})
    );
    assert_eq!(
        (&frames[1][0]["attachment"], &frames[1][0]["seq"]),
        (&json!(4), &json!(1))
    );
    let state = saved(&sockets);
    assert_eq!(
        (&state["next"], &state["watch"]),
        (
            &json!(5),
            &json!({"attachment":4,"seq":1,"include_archived":true})
        )
    );

    sockets
        .route(&(), &request(8, &watch), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"one_in_flight"}})
    );
    let unwatch = |attachment| json!({"op": "unwatch_sessions", "attachment": attachment});
    sockets
        .route(&(), &request(9, &unwatch(5)), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"not_attached"}})
    );
    sockets
        .route(&(), &request(10, &unwatch(4)), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"ok":{"answer":"detached"}})
    );
    assert!(saved(&sockets)["watch"].is_null());
}

#[tokio::test(flavor = "current_thread")]
async fn attachment_requests_name_the_attached_node_and_keep_its_other_fields() {
    let node = json!({"tree_id": "t", "agent_id": "t", "attachment": 3, "baselines": 2,
        "seq": 9, "turn": null, "agent": {"id": "c1", "mark": null}, "liveBytes": 4,
        "legacy": [1]});
    let sockets = sockets(json!({"generation": "1", "node": node}));
    let status = |attachment| json!({"op": "attachment_status", "attachment": attachment});
    sockets
        .route(&(), &request(5, &status(2)), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"not_attached"}})
    );
    sockets
        .route(&(), &request(6, &status(3)), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response", "attachment_status"]]);
    assert_eq!(frames[0][0]["id"], 6);
    assert_eq!(frames[0][1]["request_id"], 6);
    assert_eq!(frames[0][1]["baselines_sent"], 2);

    let close = json!({"op": "intent", "attachment": 3, "blobs": [],
        "intent": {"kind": "close_agent_transcript"}});
    sockets
        .route(&(), &request(11, &close), false, false)
        .await
        .unwrap();
    assert_eq!(reply(&sockets)["outcome"]["ok"]["answer"], "accepted");
    let node = &saved(&sockets)["node"];
    assert!(node["agent"].is_null(), "{node}");
    assert_eq!(
        (&node["liveBytes"], &node["legacy"]),
        (&json!(4), &json!([1]))
    );

    let quit = json!({"op": "intent", "attachment": 3, "blobs": [], "intent": {"kind": "quit"}});
    sockets
        .route(&(), &request(12, &quit), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["detached"]]);
    assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(frames[1][0], json!({"frame": "detached", "attachment": 3}));
    assert!(saved(&sockets)["node"].is_null());
}

#[tokio::test(flavor = "current_thread")]
async fn ping_answers_and_bye_closes() {
    let sockets = sockets(json!({"generation": "1"}));
    let ping = request(2, &json!({"op": "ping"}));
    sockets.route(&(), &ping, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets),
        json!({"frame":"response","id":2,"outcome":{"ok":{"answer":"pong"}}})
    );
    let bye = json!({"frame": "bye"}).to_string();
    sockets.route(&(), &bye, false, false).await.unwrap();
    assert_eq!(reply(&sockets)["frame"], "bye");
    assert_eq!(*sockets.host().closed.borrow(), Some((1000, String::new())));
}

#[tokio::test(flavor = "current_thread")]
async fn sends_close_a_revoked_or_flooded_connection_instead() {
    let revoked = sockets(json!({"generation": "1", "principal": "eve"}));
    let watch = request(
        1,
        &json!({"op": "watch_sessions", "include_archived": false}),
    );
    revoked.route(&(), &watch, false, false).await.unwrap();
    assert_eq!(sent(&revoked), NOTHING);
    assert_eq!(
        *revoked.host().closed.borrow(),
        Some((1008, "access revoked".to_owned()))
    );

    // 8 MiB per second: 100 ms decays about 839 KB of the charge.
    let rate = 8.0 * 1024.0 * 1024.0;
    let flooded = sockets(json!({"generation": "1", "outputBytes": rate + 900_000.0,
        "outputAt": NOW - 100}));
    flooded.route(&(), &watch, false, false).await.unwrap();
    assert_eq!(sent(&flooded), NOTHING);
    assert_eq!(
        *flooded.host().closed.borrow(),
        Some((1008, "output queue full".to_owned()))
    );
    // The same charge 200 ms later has decayed below the bound.
    let decayed = sockets(json!({"generation": "1", "outputBytes": rate + 900_000.0,
        "outputAt": NOW - 200}));
    decayed.route(&(), &watch, false, false).await.unwrap();
    assert_eq!(sent(&decayed).len(), 2);
    assert!(decayed.host().closed.borrow().is_none());
}

const TREE: &str = "00000000-0000-4000-8000-000000000020";

/// Home's directory row for one session of `TREE`.
fn project(sockets: &HomeSockets<Host>) {
    let projection = DirectoryProjection {
        proto: 1,
        stream: Stream {
            src: format!("tree:{TREE}"),
            dst: "home".into(),
        },
        revision: 1,
        body: Some(json!({"session": "s1", "title": "auto", "archived": false})),
    };
    sockets
        .run(|home| home.project_directory(&projection))
        .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn renames_and_archives_change_the_directory_and_answer_for_the_session() {
    let sockets = sockets(json!({"generation": "1"}));
    project(&sockets);
    let rename = |session: &str, title: &str| {
        request(
            3,
            &json!({"op": "rename_session", "session": session, "title": title}),
        )
    };
    sockets
        .route(&(), &rename("s1", "named"), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"ok":{"answer":"renamed","session":"s1","title":"named"}})
    );
    assert_eq!(*sockets.host().changed.borrow(), [TREE]);

    sockets
        .route(&(), &rename("s1", "   "), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"],
        json!({"refusal":"session_lifecycle_refused","session":"s1",
            "reason":{"reason":"invalid_title","kind":"empty"}})
    );
    sockets
        .route(&(), &rename("s2", "named"), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"unknown_session"}})
    );
    assert_eq!(
        sockets.host().changed.borrow().len(),
        1,
        "only a rename moves the directory"
    );

    let archive = |session: &str| {
        request(
            4,
            &json!({"op": "archive_session", "session": session, "archived": true}),
        )
    };
    sockets
        .route(&(), &archive("s1"), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"ok":{"answer":"archive_updated","session":"s1","archived":true}})
    );
    sockets
        .route(&(), &archive("s2"), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"unknown_session"}})
    );
    assert_eq!(sockets.host().changed.borrow().len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn list_and_options_answer_from_the_store_and_the_bindings_runner_presence() {
    let sockets = sockets(json!({"generation": "1"}));
    let list = request(
        5,
        &json!({"op": "list_sessions", "include_archived": false}),
    );
    sockets.route(&(), &list, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets),
        json!({"frame":"response","id":5,"outcome":{"ok":{"answer":"sessions","rows":[]}}})
    );

    let pin = RunnerPin {
        machine: "m-away".to_owned(),
        runner_key: "rk".to_owned(),
        host_key: "hk".to_owned(),
    };
    sockets
        .run(|home| {
            home.apply_pairing_proof(PairingChange::Pair("away"), None, &PairingProof::Bound(pin))
        })
        .unwrap();
    let options = request(6, &json!({"op": "session_options"}));
    sockets.route(&(), &options, false, false).await.unwrap();
    let reply = &reply(&sockets);
    assert_eq!(reply["id"], 6);
    let runner = &reply["outcome"]["ok"]["options"]["runners"][0];
    assert_eq!(runner["runner"]["runner_id"], "m-away");
    assert_eq!(runner["status"]["reason"]["reason"], "runner_unreachable");
}

const TURN: &str = "00000000-0000-4000-8000-0000000000aa";
const DRAFT: &str = "00000000-0000-4000-8000-0000000000d1";

/// A connection attached to the root of `TREE`, running `turn`.
fn attached(turn: Option<&str>) -> HomeSockets<Host> {
    sockets(
        json!({"generation": "1", "node": {"tree_id": TREE, "agent_id": TREE,
        "attachment": 2, "seq": 5, "turn": turn, "baselines": 1, "line": "l1"}}),
    )
}

fn chunk(blob: &str, offset: usize, bytes: &[u8], last: bool) -> String {
    use base64::Engine as _;
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    json!({"frame": "blob", "id": blob, "offset": offset, "data": data, "last": last}).to_string()
}

fn intent(id: u64, intent: &Value, blobs: &[&str]) -> String {
    request(
        id,
        &json!({"op": "intent", "attachment": 2, "intent": intent, "blobs": blobs,
            "client_id": DRAFT}),
    )
}

fn uploads(sockets: &HomeSockets<Host>) -> i64 {
    sockets
        .run(|home| {
            Ok(home
                .object
                .sql()
                .optional(
                    concat!(
                        "SELECT ",
                        crate::sql_i64!("count(*)"),
                        " FROM home_wire_upload"
                    ),
                    &[],
                    |row| row.i64(0),
                )?
                .unwrap_or_default())
        })
        .unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn a_submission_takes_its_uploaded_chunks_in_order_and_shows_the_accepted_draft() {
    let sockets = attached(None);
    for frame in [
        chunk("b1", 0, b"\x89PN", false),
        chunk("b1", 3, b"G!", true),
    ] {
        sockets.route(&(), &frame, false, false).await.unwrap();
    }
    assert!(
        sent(&sockets).is_empty(),
        "accepted chunks are not answered"
    );
    let prompt = json!({"kind": "prompt", "body": {"text": "", "images": [
        {"name": "shot.png", "media_type": "image/png", "bytes": "", "source_dimensions": null}]}});
    sockets
        .route(&(), &intent(9, &prompt, &["b1"]), false, false)
        .await
        .unwrap();

    let (request, images) = sockets.host().submitted.take().pop().unwrap();
    assert_eq!(
        (
            request.tree_id.as_str(),
            request.request_id.as_str(),
            request.text.as_str()
        ),
        (TREE, DRAFT, "[image: shot.png]")
    );
    assert!(request.has_images && request.target_turn_id.is_none());
    assert_eq!(images[0].bytes, b"\x89PNG!");
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["event"]]);
    assert_eq!(
        frames[0][0]["outcome"],
        json!({"ok":{"answer":"accepted","duplicate":false}})
    );
    assert_eq!(
        (&frames[1][0]["attachment"], &frames[1][0]["seq"]),
        (&json!(2), &json!(6))
    );
    assert_eq!(saved(&sockets)["node"]["seq"], 6);
    assert_eq!(uploads(&sockets), 0, "a taken blob is gone");
}

#[tokio::test(flavor = "current_thread")]
async fn a_duplicate_or_pending_receipt_shows_no_new_draft() {
    let sockets = attached(Some(TURN));
    *sockets.host().receipt.borrow_mut() =
        json!({"kind": "settled", "outcome": "accepted", "duplicate": true});
    let follow = json!({"kind": "follow_up", "body": {"text": "later", "images": []}});
    sockets
        .route(&(), &intent(3, &follow, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        sent(&sockets),
        [[
            json!({"frame":"response","id":3,"outcome":{"ok":{"answer":"accepted","duplicate":true}}})
        ]]
    );
    let (request, _) = sockets.host().submitted.take().pop().unwrap();
    assert_eq!(request.target_turn_id.as_deref(), Some(TURN));

    *sockets.host().receipt.borrow_mut() = json!({"kind": "pending"});
    sockets
        .route(&(), &intent(4, &follow, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"],
        json!({"refusal": "draft_pending", "client_id": DRAFT})
    );
    assert_eq!(saved(&sockets)["node"]["seq"], 5);
}

#[tokio::test(flavor = "current_thread")]
async fn chunks_out_of_bounds_are_refused_with_their_reason() {
    let sockets = attached(None);
    // One chunk's refusals go in one send.
    let refusal = |sent: Vec<Vec<Value>>| {
        let [frames] = &sent[..] else {
            panic!("expected one send: {sent:?}");
        };
        frames
            .iter()
            .map(|frame| format!("{}:{}", frame["id"].as_str().unwrap(), frame["reason"]))
            .collect::<Vec<_>>()
    };
    // An id is bounded in UTF-16 units: 128 two-byte characters are 256
    // bytes but in bounds, and one more is not.
    let id = "é".repeat(128);
    sockets
        .route(&(), &chunk(&id, 0, b"z", false), false, false)
        .await
        .unwrap();
    assert_eq!(sent(&sockets), NOTHING);
    assert_eq!(uploads(&sockets), 1);
    let long = "é".repeat(129);
    sockets
        .route(&(), &chunk(&long, 0, b"z", false), false, false)
        .await
        .unwrap();
    assert_eq!(refusal(sent(&sockets)), [format!("{long}:\"malformed\"")]);
    sockets.closed(&()).unwrap();

    // Base64 with stray bits is not the canonical encoding of any bytes.
    let stray = json!({"frame": "blob", "id": "x", "offset": 0, "data": "QR==", "last": true});
    sockets
        .route(&(), &stray.to_string(), false, false)
        .await
        .unwrap();
    assert_eq!(refusal(sent(&sockets)), ["x:\"malformed\""]);

    // A gap discards what the blob already held.
    sockets
        .route(&(), &chunk("g", 0, b"ab", false), false, false)
        .await
        .unwrap();
    sockets
        .route(&(), &chunk("g", 5, b"cd", true), false, false)
        .await
        .unwrap();
    assert_eq!(refusal(sent(&sockets)), ["g:\"malformed\""]);
    assert_eq!(uploads(&sockets), 0);

    // An eighth pending blob is the last; a ninth drops them all.
    for blob in 0..8 {
        let id = format!("p{blob}");
        sockets
            .route(&(), &chunk(&id, 0, b"z", false), false, false)
            .await
            .unwrap();
    }
    assert_eq!(sent(&sockets), NOTHING);
    sockets
        .route(&(), &chunk("p8", 0, b"z", false), false, false)
        .await
        .unwrap();
    let refused = refusal(sent(&sockets));
    assert_eq!(refused.len(), 9);
    assert_eq!(refused[0], "p8:\"pending_limit\"");
    assert_eq!(uploads(&sockets), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_submission_that_cannot_proceed_discards_its_uploads() {
    let sockets = attached(None);
    sockets
        .route(&(), &chunk("b1", 0, b"img", true), false, false)
        .await
        .unwrap();
    let image =
        json!({"name": "", "media_type": "image/png", "bytes": "", "source_dimensions": null});
    let steer = json!({"kind": "steer", "body": {"text": "now", "images": [image]}});
    // No turn to steer: the root runs none.
    sockets
        .route(&(), &intent(4, &steer, &["b1"]), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["blob_refused"], ["response"]]);
    assert_eq!(
        frames[0][0],
        json!({"frame":"blob_refused","id":"b1","reason":"discarded"})
    );
    assert_eq!(
        frames[1][0]["outcome"]["refused"],
        json!({"refusal":"session_unavailable","detail":"hosted session operation refused"})
    );
    assert_eq!(uploads(&sockets), 0);
    assert!(sockets.host().submitted.borrow().is_empty());

    // A submission on another attachment is not attached.
    sockets
        .route(&(), &chunk("b2", 0, b"img", true), false, false)
        .await
        .unwrap();
    let other = request(
        5,
        &json!({"op": "intent", "attachment": 7, "client_id": DRAFT,
        "intent": {"kind": "prompt", "body": {"text": "", "images": [image]}}, "blobs": ["b2"]}),
    );
    sockets.route(&(), &other, false, false).await.unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["blob_refused"], ["response"]]);
    assert_eq!(frames[0][0]["reason"], "discarded");
    assert_eq!(
        frames[1][0]["outcome"]["refused"]["refusal"],
        "not_attached"
    );
    assert_eq!(uploads(&sockets), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn operator_mail_reaches_only_the_root_as_a_submission() {
    let sockets = attached(Some(TURN));
    let mail = |target: &str, urgent: bool| {
        json!({"kind": "mail_topology_node", "body": {"agent_id": target, "message": "look",
            "urgent": urgent}})
    };
    sockets
        .route(&(), &intent(6, &mail("c1", true), &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"],
        json!({"refusal":"mail_refused","detail":"hosted operator mail reaches only the root"})
    );
    sockets
        .route(&(), &intent(7, &mail(TREE, true), &[]), false, false)
        .await
        .unwrap();
    let (mailed, _) = sockets.host().submitted.take().pop().unwrap();
    assert_eq!(
        serde_json::to_value(&mailed).unwrap()["mode"],
        json!("steer")
    );
    assert_eq!(
        (mailed.text.as_str(), mailed.target_turn_id.as_deref()),
        ("look", Some(TURN))
    );
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["event"]]);
    assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(frames[1][0]["seq"], 6);

    let anonymous = request(
        8,
        &json!({"op": "intent", "attachment": 2, "blobs": [],
        "intent": mail(TREE, false)}),
    );
    sockets.route(&(), &anonymous, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"]["refusal"],
        "malformed"
    );

    let child = sockets_on_child();
    child
        .route(&(), &intent(9, &mail(TREE, false), &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&child)["outcome"]["refused"],
        json!({"refusal":"unsupported","detail":"intent requires a root attachment"})
    );
}

fn sockets_on_child() -> HomeSockets<Host> {
    sockets(
        json!({"generation": "1", "node": {"tree_id": TREE, "agent_id": "c1",
        "attachment": 2, "seq": 0, "turn": null}}),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn a_closed_connection_and_expired_uploads_leave_no_chunks() {
    let sockets = attached(None);
    sockets
        .route(&(), &chunk("b1", 0, b"img", false), false, false)
        .await
        .unwrap();
    sockets.closed(&()).unwrap();
    assert_eq!(uploads(&sockets), 0);

    sockets
        .route(&(), &chunk("b2", 0, b"img", false), false, false)
        .await
        .unwrap();
    sockets.host().now.set(NOW + 10 * 60 * 1000 - 1);
    sockets.sweep().unwrap();
    assert_eq!(uploads(&sockets), 1, "not yet expired");
    sockets.host().now.set(NOW + 10 * 60 * 1000);
    sockets.sweep().unwrap();
    assert_eq!(uploads(&sockets), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_connection_that_cannot_be_read_or_saved_fails_its_route() {
    let ping = request(2, &json!({"op": "ping"}));
    let answer = json!({"frame":"response","id":2,"outcome":{"ok":{"answer":"pong"}}});

    // A saved connection Home cannot read fails each call unanswered, but
    // its uploads still go when the socket closes.
    let unreadable = attached(None);
    unreadable
        .route(&(), &chunk("b1", 0, b"img", false), false, false)
        .await
        .unwrap();
    *unreadable.host().attachment.borrow_mut() = Some(json!({"conn": "c"}).to_string());
    assert!(unreadable.route(&(), &ping, false, false).await.is_err());
    assert!(unreadable.hello_timeout(&()).is_err());
    assert_eq!(sent(&unreadable), NOTHING);
    assert_eq!(*unreadable.host().closed.borrow(), None);
    unreadable.closed(&()).unwrap();
    assert_eq!(uploads(&unreadable), 0);

    let platform = sockets(json!({"generation": "1"}));
    platform.host().fails.borrow_mut().push("attachment");
    assert!(platform.route(&(), &ping, false, false).await.is_err());
    assert!(platform.closed(&()).is_err());

    // A request whose refusal cannot be sent either fails, with what it
    // changed saved first.
    let unsent = sockets(json!({"generation": "1"}));
    unsent.host().fails.borrow_mut().push("send");
    assert!(unsent.route(&(), &ping, false, false).await.is_err());
    assert!(saved(&unsent)["outputBytes"].as_f64().unwrap() > 0.0);

    // A connection that cannot be saved fails after its answer.
    let unsaved = sockets(json!({"generation": "1"}));
    unsaved.host().fails.borrow_mut().push("save");
    assert!(unsaved.route(&(), &ping, false, false).await.is_err());
    assert_eq!(sent(&unsaved), [[answer]]);
    let hello =
        json!({"frame": "hello", "proto": 14, "binary_id": "client", "caps": []}).to_string();
    assert!(unsaved.route(&(), &hello, true, false).await.is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn an_attach_naming_no_node_keeps_its_full_request_id() {
    let sockets = sockets(json!({"generation": "1"}));
    let attach = json!({"frame": "request", "id": u64::MAX,
        "op": {"op": "attach", "node": {"tree_id": "tree", "agent_id": "x".repeat(129)}}});
    sockets
        .route(&(), &attach.to_string(), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets),
        json!({"frame":"response","id":u64::MAX,"outcome":{"refused":{"refusal":"unknown_node"}}})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn requests_refused_on_decoding_are_answered_malformed() {
    let sockets = attached(None);
    let new_session = |extra: Value| {
        let mut op = json!({"op": "new_session", "request_id": DRAFT,
            "runner": {"name": "remote", "runner_id": "machine"}, "workspace": "/work",
            "profile": "main"});
        op.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        request(4, &op)
    };
    for conflict in [
        json!({"template": "coder"}),
        json!({"model": {"account": "claude", "model": "m"}}),
    ] {
        sockets
            .route(&(), &new_session(conflict), false, false)
            .await
            .unwrap();
        assert_eq!(
            reply(&sockets)["outcome"]["refused"],
            json!({"refusal": "malformed",
                "detail": "profile cannot be combined with template or model"})
        );
    }
    let long =
        json!({"kind": "stop_processes", "body": {"id": "x".repeat(129), "interrupt": false}});
    sockets
        .route(&(), &intent(5, &long, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"],
        json!({"refusal": "malformed", "detail": "invalid process or agent id"})
    );
}

/// Home's directory row for session `s1` of `TREE`, as a Tree projects it.
fn project_listed(sockets: &HomeSockets<Host>) {
    let projection = DirectoryProjection {
        proto: 1,
        stream: Stream {
            src: format!("tree:{TREE}"),
            dst: "home".into(),
        },
        revision: 1,
        body: Some(json!({"session": "s1", "node": {"tree_id": TREE, "agent_id": TREE}})),
    };
    sockets
        .run(|home| home.project_directory(&projection))
        .unwrap();
}

fn running(sockets: &HomeSockets<Host>, turns: &[Option<&str>]) {
    *sockets.host().root_turns.borrow_mut() =
        turns.iter().map(|turn| turn.map(str::to_owned)).collect();
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_stop_answers_stopped_once_its_turn_has_ended() {
    let sockets = attached(Some(TURN));
    project_listed(&sockets);
    let stop = request(9, &json!({"op": "stop_session", "session": "s1"}));
    // The turn is still running at the stop and at the first look.
    running(&sockets, &[Some(TURN), Some(TURN), None]);
    sockets.route(&(), &stop, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"ok":{"answer":"stopped","runner_pending":false}})
    );
    let (kind, request) = sockets.host().tree_requests.take().pop().unwrap();
    assert_eq!(kind, "stop_session");
    assert_eq!(
        request,
        json!({"request_id": "54228563-27ed-b72e-1ff9-cf6204e45456", "tree_id": TREE, "turn": TURN}),
        "the operation id is the connection's request id, hashed"
    );
    assert_eq!(
        sockets.host().process_stops.take(),
        [json!({"tree_id": TREE, "agent": null, "id": null, "interrupt": false})]
    );

    // A turn that outlives the wait is not proof of a stop.
    running(&sockets, &[Some(TURN)]);
    let start = sockets.host().now.get();
    sockets.route(&(), &stop, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"],
        json!({"refusal":"session_unavailable",
            "detail":"outcome unknown; read state before retrying"})
    );
    assert_eq!(sockets.host().now.get() - start, 2_000);
}

#[tokio::test(flavor = "current_thread")]
async fn an_idle_session_stops_its_processes_and_an_unlisted_one_is_unknown() {
    let sockets = attached(None);
    project_listed(&sockets);
    sockets
        .route(
            &(),
            &request(3, &json!({"op": "stop_session", "session": "s1"})),
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(reply(&sockets)["outcome"]["ok"]["answer"], "stopped");
    assert!(sockets.host().tree_requests.borrow().is_empty());
    assert_eq!(sockets.host().process_stops.take().len(), 1);

    sockets
        .route(
            &(),
            &request(4, &json!({"op": "stop_session", "session": "s9"})),
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"unknown_session"}})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_release_detaches_every_connection_on_the_session() {
    let sockets = attached(None);
    project_listed(&sockets);
    running(&sockets, &[Some(TURN)]);
    sockets
        .route(
            &(),
            &request(5, &json!({"op": "release_session", "session": "s1"})),
            false,
            false,
        )
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["detached"], ["response"]]);
    assert_eq!(frames[0][0], json!({"frame": "detached", "attachment": 2}));
    assert_eq!(
        frames[1][0]["outcome"],
        json!({"ok":{"answer":"resident","reason":"work"}})
    );
    assert!(saved(&sockets)["node"].is_null());
    assert_eq!(*sockets.host().released.borrow(), [TREE]);
}

#[tokio::test(flavor = "current_thread")]
async fn an_idle_interrupt_withdraws_the_unstarted_prompt() {
    let sockets = attached(None);
    let interrupt = json!({"kind": "interrupt"});
    sockets
        .route(&(), &intent(6, &interrupt, &[]), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["event"]]);
    assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(
        (&frames[1][0]["seq"], &frames[1][0]["observation"]["kind"]),
        (&json!(6), &json!("prompt_correlation_reset"))
    );
    assert_eq!(
        sockets.host().edits.take(),
        [("l1".to_owned(), QueueEdit::Withdraw)]
    );
    assert!(sockets.host().tree_requests.borrow().is_empty());

    // A running turn takes the exact-turn interrupt instead.
    let busy = attached(Some(TURN));
    *busy.host().tree_receipt.borrow_mut() = json!({"kind": "reserved"});
    busy.route(&(), &intent(9, &interrupt, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&busy)["outcome"],
        json!({"ok":{"answer":"accepted","duplicate":false}})
    );
    assert_eq!(busy.host().tree_requests.take()[0].1["turn"], TURN);
    assert!(
        busy.host().process_stops.borrow().is_empty(),
        "an interrupt leaves processes"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn node_requests_name_the_attached_root_and_answer_their_receipt() {
    let sockets = attached(Some(TURN));
    *sockets.host().tree_receipt.borrow_mut() =
        json!({"kind": "rejected", "code": "grant_denied", "message": "no"});
    let close = json!({"kind": "close_topology_node", "body": {"agent_id": "c1"}});
    sockets
        .route(&(), &intent(9, &close, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"out_of_reach"}})
    );
    let (kind, request) = sockets.host().tree_requests.take().pop().unwrap();
    assert_eq!(kind, "Close");
    assert_eq!(
        request,
        json!({"request_id": "54228563-27ed-b72e-1ff9-cf6204e45456", "tree_id": TREE,
            "caller": TREE, "target": "c1"})
    );
    sockets
        .route(
            &(),
            &intent(10, &json!({"kind": "stop_all_topology"}), &[]),
            false,
            false,
        )
        .await
        .unwrap();
    let (kind, request) = sockets.host().tree_requests.take().pop().unwrap();
    assert_eq!(
        (kind.as_str(), &request["target"]),
        ("StopAll", &json!(TREE))
    );

    let child = sockets_on_child();
    child
        .route(&(), &intent(9, &close, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&child)["outcome"]["refused"]["detail"],
        "intent requires a root attachment"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_process_stop_answers_with_what_its_lines_said() {
    let sockets = attached(None);
    let stop =
        json!({"kind": "stop_topology_node_processes", "body": {"agent_id": "c1", "id": null}});
    for (kind, outcome) in [
        (
            "accepted",
            json!({"ok":{"answer":"accepted","duplicate":false}}),
        ),
        (
            "unknown_node",
            json!({"refused":{"refusal":"unknown_node"}}),
        ),
        (
            "not_served",
            json!({"refused":{"refusal":"unsupported",
            "detail":"not supported by the hosted home"}}),
        ),
        (
            "retry_later",
            json!({"refused":{"refusal":"session_unavailable",
            "detail":"outcome unknown; read state before retrying"}}),
        ),
    ] {
        *sockets.host().stop_reply.borrow_mut() = kind.to_owned();
        sockets
            .route(&(), &intent(9, &stop, &[]), false, false)
            .await
            .unwrap();
        assert_eq!(reply(&sockets)["outcome"], outcome, "{kind}");
    }
    assert_eq!(
        sockets.host().process_stops.take()[0],
        json!({"tree_id": TREE, "agent": "c1", "id": null, "interrupt": false})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_session_answers_its_creation_receipt() {
    let sockets = attached(None);
    *sockets.host().tree_receipt.borrow_mut() =
        json!({"kind": "created", "tree_id": TREE, "session_id": "s1"});
    let create = request(
        4,
        &json!({"op": "new_session", "request_id": DRAFT,
        "runner": {"name": "remote", "runner_id": "machine"}, "workspace": "/work",
        "profile": "main"}),
    );
    sockets.route(&(), &create, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"ok":{"answer":"created","session":"s1",
            "node":{"tree_id":TREE,"agent_id":TREE},"environment":"host"}})
    );
    let (kind, request) = sockets.host().tree_requests.take().pop().unwrap();
    assert_eq!(
        (kind.as_str(), &request["profile"]),
        ("new_session", &json!("main"))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_session_passes_inline_choices_and_keeps_the_placement_only_shape() {
    let sockets = attached(None);
    let create = |extra: Value| {
        let mut op = json!({"op": "new_session", "request_id": DRAFT,
            "runner": {"name": "remote", "runner_id": "machine"}, "workspace": "/work"});
        op.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        request(9, &op)
    };
    sockets
        .route(&(), &create(json!({"profile": "main"})), false, false)
        .await
        .unwrap();
    // A placement-only request reaches Home exactly as before.
    assert_eq!(
        sockets.host().tree_requests.take().pop().unwrap().1,
        json!({"request_id": DRAFT, "runner": {"name": "remote", "runner_id": "machine"},
            "workspace": "/work", "profile": "main"})
    );
    let chosen = json!({"accounts": [{"kind": "claude", "account": "claude/work"}],
        "template": "coder", "model": {"account": "claude", "model": "claude-sonnet-5"}});
    sockets
        .route(&(), &create(chosen), false, false)
        .await
        .unwrap();
    let (_, request) = sockets.host().tree_requests.take().pop().unwrap();
    assert_eq!(
        (
            &request["accounts"],
            &request["template"],
            &request["model"]
        ),
        (
            &json!([{"kind": "claude", "account": "claude/work"}]),
            &json!("coder"),
            &json!({"account": "claude", "model": "claude-sonnet-5"})
        )
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_root_process_stop_names_its_process_and_interrupt() {
    let sockets = attached(None);
    let stop = json!({"kind": "stop_processes", "body": {"id": "l:p1", "interrupt": true}});
    sockets
        .route(&(), &intent(7, &stop, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        sockets.host().process_stops.take(),
        [json!({"tree_id": TREE, "agent": null, "id": "l:p1", "interrupt": true})]
    );
    let interrupt = json!({"kind": "interrupt_topology_node", "body": {"agent_id": "c1"}});
    sockets
        .route(&(), &intent(8, &interrupt, &[]), false, false)
        .await
        .unwrap();
    let (kind, request) = sockets.host().tree_requests.take().pop().unwrap();
    assert_eq!(
        (kind.as_str(), &request["target"]),
        ("Interrupt", &json!("c1"))
    );
}

fn topology_tree(revision: u64) -> Value {
    json!({"tree_id": TREE, "revision": revision, "state": "live", "solicited": false,
        "nodes": []})
}

#[tokio::test(flavor = "current_thread")]
async fn a_topology_refresh_answers_then_sends_the_tree_it_read() {
    let sockets = attached(None);
    let refresh = json!({"kind": "refresh_topology_tree"});
    sockets.host().answer("topology", Some(topology_tree(4)));
    sockets
        .route(&(), &intent(7, &refresh, &[]), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["event"]]);
    assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(
        (&frames[1][0]["attachment"], &frames[1][0]["seq"]),
        (&json!(2), &json!(6))
    );
    let node = &saved(&sockets)["node"];
    assert_eq!((&node["seq"], &node["topologyRev"]), (&json!(6), &json!(4)));
    assert_eq!(
        sockets.host().object_reads.take(),
        [("topology".to_owned(), json!([TREE]))]
    );

    // A tree that is gone is an unknown node; one that cannot answer is
    // refused, as is a request on another attachment.
    sockets.host().answer("topology", None);
    sockets
        .route(&(), &intent(8, &refresh, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"unknown_node"}})
    );
    sockets.host().object_answers.borrow_mut().clear();
    sockets
        .route(&(), &intent(9, &refresh, &[]), false, false)
        .await
        .unwrap();
    assert!(reply(&sockets)["outcome"]["refused"].is_object());
    let other = json!({"op": "intent", "attachment": 9, "blobs": [], "intent": refresh});
    sockets
        .route(&(), &request(10, &other), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"not_attached"}})
    );
    assert_eq!(saved(&sockets)["node"]["seq"], 6);
}

#[tokio::test(flavor = "current_thread")]
async fn history_reads_send_the_trees_frames_for_the_attached_cursor() {
    let sockets = sockets(
        json!({"generation": "1", "node": {"tree_id": TREE, "agent_id": "c1",
        "attachment": 2, "seq": 5, "turn": null, "cursor": "17", "terminal": null}}),
    );
    let page = json!({"frame": "response", "id": 7, "outcome": {"ok": {"answer": "accepted"}}});
    sockets.host().answer(
        "wire_attach",
        Some(json!({"cursor": "17", "seq": 5, "frames": [page.to_string()]})),
    );
    let older = json!({"op": "older_history", "attachment": 2, "cursor": "t:x"});
    sockets
        .route(&(), &request(7, &older), false, false)
        .await
        .unwrap();
    assert_eq!(sent(&sockets), [[page]]);
    let (operation, arguments) = sockets.host().object_reads.take().remove(0);
    assert_eq!(operation, "wire_attach");
    assert_eq!(
        arguments,
        json!([TREE, "c1", {"attachment": 2, "generation": "1", "id": "7", "retained": null,
            "cursor": "17", "turn": null, "terminal": null, "seq": 5,
            "history": {"kind": "older", "cursor": "t:x"}, "seed": null}])
    );
    // A history read sends no event, so the attachment's sequence stays.
    assert_eq!(saved(&sockets)["node"]["seq"], 5);

    sockets.host().answer("wire_attach", None);
    let key = RowKey::new(4, Lane::Runtime, 0);
    let row = json!({"op": "read_transcript_row", "attachment": 2, "offset": 3, "row": key});
    sockets
        .route(&(), &request(8, &row), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"unknown_node"}})
    );
    let (_, arguments) = sockets.host().object_reads.take().remove(0);
    assert_eq!(arguments[2]["history"]["kind"], "row");
    assert_eq!(arguments[2]["history"]["offset"], 3);
}

#[tokio::test(flavor = "current_thread")]
async fn call_detail_answers_then_sends_what_the_tree_and_line_hold() {
    let sockets = attached(None);
    project_listed(&sockets);
    let detail = |call: &str, session: &str| json!({"kind": "request_call_detail", "body": {"call_id": call, "session_id": session}});
    sockets.host().answer(
        "call_target",
        Some(json!({"kind": "line", "line": "line:l1", "preview": null})),
    );
    sockets.host().answer(
        "call_detail",
        Some(json!({"kind": "found", "input": "{}", "output": "done",
            "input_truncated": false, "output_truncated": false})),
    );
    // 100 two-byte characters are 200 bytes but 100 UTF-16 units: in bounds.
    let call = "é".repeat(100);
    sockets
        .route(&(), &intent(7, &detail(&call, "s1"), &[]), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["event"]]);
    assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(
        (&frames[1][0]["attachment"], &frames[1][0]["seq"]),
        (&json!(2), &json!(6))
    );
    assert_eq!(saved(&sockets)["node"]["seq"], 6);
    assert_eq!(
        sockets.host().object_reads.take(),
        [
            ("call_target".to_owned(), json!([TREE, null, call])),
            ("call_detail".to_owned(), json!(["line:l1", call])),
        ]
    );

    // A Tree that cannot answer leaves both parts empty; the Line is not read.
    sockets.host().object_answers.borrow_mut().clear();
    sockets
        .route(&(), &intent(8, &detail("c", "s1"), &[]), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["event"]]);
    assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(frames[1][0]["seq"], 7);
    assert_eq!(sockets.host().object_reads.take().len(), 1);

    let long = intent(9, &detail(&"c".repeat(129), "s1"), &[]);
    sockets.route(&(), &long, false, false).await.unwrap();
    assert!(reply(&sockets)["outcome"]["refused"].is_object());
    let elsewhere = intent(10, &detail("c", "s2"), &[]);
    sockets.route(&(), &elsewhere, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"unknown_session"}})
    );
    assert_eq!(sockets.host().object_reads.take(), []);
}

#[tokio::test(flavor = "current_thread")]
async fn compaction_names_one_operation_per_request_and_answers_the_lines_verdict() {
    let sockets = attached(None);
    let compact = |id| intent(id, &json!({"kind": "compact"}), &[]);
    let mut outcomes = Vec::new();
    for (id, kind) in [
        (9, "accepted"),
        (10, "busy"),
        (11, "in_flight"),
        (12, "nothing"),
        (13, "x"),
    ] {
        sockets
            .host()
            .answer("compact", Some(json!({"kind": kind})));
        sockets
            .route(&(), &compact(id), false, false)
            .await
            .unwrap();
        outcomes.push(reply(&sockets)["outcome"].clone());
    }
    assert_eq!(
        outcomes[0],
        json!({"ok": {"answer": "accepted", "duplicate": false}})
    );
    let unavailable =
        |detail: &str| json!({"refused": {"refusal": "session_unavailable", "detail": detail}});
    assert_eq!(
        outcomes[1],
        unavailable("compaction waits for an idle session")
    );
    assert_eq!(outcomes[2], outcomes[1]);
    assert_eq!(outcomes[3], unavailable("nothing to compact yet"));
    assert!(outcomes[4]["refused"].is_object(), "{}", outcomes[4]);
    // The operation is the request's id on this connection, as the binding
    // computed it: the first 16 bytes of SHA-256("c:9") as a UUID.
    let (_, arguments) = sockets.host().object_reads.take().remove(0);
    assert_eq!(
        arguments,
        json!(["l1", "compact:54228563-27ed-b72e-1ff9-cf6204e45456"])
    );

    // Only a root with a line compacts.
    let child = sockets_on_child();
    child.route(&(), &compact(9), false, false).await.unwrap();
    assert_eq!(
        reply(&child)["outcome"]["refused"]["refusal"],
        "unsupported"
    );
    let lineless = self::sockets(json!({"generation": "1", "node": {"tree_id": TREE,
        "agent_id": TREE, "attachment": 2, "seq": 0, "turn": null}}));
    lineless
        .route(&(), &compact(9), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&lineless)["outcome"]["refused"]["refusal"],
        "unsupported"
    );
    assert_eq!(lineless.host().reads(), Vec::<String>::new());
}

fn fork_source() -> Value {
    // The rest of a source is the Tree's, and passes through unread.
    json!({"source_line": "00000000-0000-4000-8000-0000000000a1", "source_head": "h7",
        "settings_revision": 1, "profile": {"opaque": true}})
}

#[tokio::test(flavor = "current_thread")]
async fn a_fork_exports_the_idle_head_and_moves_the_attachment_to_the_new_session() {
    let sockets = attached(None);
    let fork = |id, account: Option<&str>| {
        let mut body = json!({"compact": false});
        if let Some(account) = account {
            body["account"] = json!(account);
        }
        intent(id, &json!({"kind": "fork_session", "body": body}), &[])
    };
    let outcome = |sockets: &HomeSockets<Host>| reply(sockets)["outcome"].clone();

    // A busy root has no fork source.
    sockets.host().answer("fork_source", None);
    sockets
        .route(&(), &fork(1, None), false, false)
        .await
        .unwrap();
    assert_eq!(
        outcome(&sockets),
        json!({"refused": {"refusal": "session_unavailable",
            "detail": "fork waits for an idle session"}})
    );

    sockets.host().answer("fork_source", Some(fork_source()));
    sockets.host().answer(
        "export_history",
        Some(json!({"refused": {"processes": true, "reason": "busy"}})),
    );
    sockets
        .route(&(), &fork(2, None), false, false)
        .await
        .unwrap();
    assert_eq!(
        outcome(&sockets)["refused"]["detail"],
        "fork waits for the session's background processes to end"
    );
    sockets
        .host()
        .answer("export_history", Some(json!({"refused": {"reason": "x"}})));
    sockets
        .route(&(), &fork(3, None), false, false)
        .await
        .unwrap();
    assert_eq!(
        outcome(&sockets)["refused"]["detail"],
        "fork waits for an idle session"
    );

    // Only the export's digest is read; the rest of the document is not.
    sockets.host().answer(
        "export_history",
        Some(json!({"export": {"history_digest": "d1", "version": 99, "anything": [1]}})),
    );
    sockets
        .host()
        .answer("fork_session", Some(json!({"kind": "pending"})));
    sockets.host().object_reads.take();
    sockets
        .route(&(), &fork(4, Some("")), false, false)
        .await
        .unwrap();
    assert_eq!(
        outcome(&sockets)["refused"]["refusal"],
        "session_unavailable"
    );
    let reads = sockets.host().object_reads.take();
    assert_eq!(
        reads[1],
        (
            "export_history".to_owned(),
            json!(["line:00000000-0000-4000-8000-0000000000a1", "h7"])
        )
    );
    let mut expected = json!({"request_id": DRAFT, "tree_id": TREE, "source": fork_source(),
        "history_digest": "d1"});
    assert_eq!(reads[2], ("fork_session".to_owned(), expected.clone()));

    let fork_tree = "00000000-0000-4000-8000-000000000021";
    sockets.host().answer(
        "fork_session",
        Some(json!({"kind": "created", "tree_id": fork_tree, "session_id": "s2"})),
    );
    sockets
        .route(&(), &fork(5, Some("acct")), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["moved"]]);
    assert_eq!(
        frames[0][0]["outcome"],
        json!({"ok": {"answer": "moved", "node": {"tree_id": fork_tree, "agent_id": fork_tree}}})
    );
    assert_eq!(frames[1][0]["attachment"], 2);
    assert!(saved(&sockets)["node"].is_null());
    expected["account"] = json!("acct");
    assert_eq!(sockets.host().object_reads.take()[2].1, expected);
}

#[tokio::test(flavor = "current_thread")]
async fn a_delete_waits_for_a_quiet_tree_then_releases_and_forgets_it() {
    let busy = json!({"refused": {"refusal": "session_lifecycle_refused", "session": "s1",
        "reason": {"reason": "busy", "turn": true, "children": [], "children_truncated": false,
            "processes": [], "processes_truncated": false, "state_unknown": false}}});
    let delete = |id| request(id, &json!({"op": "delete_session", "session": "s1"}));
    let sockets = attached(None);
    let host = sockets.host();
    sockets.route(&(), &delete(1), false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused": {"refusal": "unknown_session"}})
    );
    project_listed(&sockets);

    // A running turn its line cannot withdraw keeps the session busy.
    host.edit_applies.set(None);
    host.answer("close_for_delete", Some(json!(false)));
    host.answer("root_line", Some(json!("line:l1")));
    host.answer("deliver_now", Some(json!(false)));
    sockets.route(&(), &delete(2), false, false).await.unwrap();
    assert_eq!(reply(&sockets)["outcome"], busy);
    assert_eq!(
        host.reads(),
        ["close_for_delete", "root_line", "deliver_now"]
    );
    let edits: Vec<_> = host
        .edits
        .take()
        .into_iter()
        .map(|(line, edit)| (line, serde_json::to_value(edit).unwrap()["op"].clone()))
        .collect();
    assert_eq!(
        edits,
        [
            ("line:l1".to_owned(), json!("withdraw")),
            ("line:l1".to_owned(), json!("discard_held"))
        ]
    );

    // A withdrawn prompt lets the line settle; the delete looks every
    // 100 ms for five seconds, then gives up.
    host.edit_applies.set(Some(true));
    sockets.route(&(), &delete(3), false, false).await.unwrap();
    assert_eq!(reply(&sockets)["outcome"], busy);
    let reads = host.reads();
    assert_eq!(
        reads
            .iter()
            .filter(|read| *read == "close_for_delete")
            .count(),
        51
    );
    assert_eq!(host.now.get(), NOW + 5_000);

    // Once the tree closes, the session is deleted even when the tree
    // cannot be told to forget it or the import hold to drop.
    host.answers(
        "close_for_delete",
        vec![Some(json!(false)), Some(json!(true))],
    );
    sockets.route(&(), &delete(4), false, false).await.unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["detached"], ["response"]]);
    assert_eq!(frames[0][0], json!({"frame": "detached", "attachment": 2}));
    assert_eq!(
        frames[1][0]["outcome"],
        json!({"ok": {"answer": "deleted", "session": "s1"}})
    );
    assert_eq!(
        host.reads(),
        [
            "close_for_delete",
            "root_line",
            "deliver_now",
            "close_for_delete",
            "forget",
            "release_import"
        ]
    );
    assert!(saved(&sockets)["node"].is_null());
    assert_eq!(host.released.take(), [TREE]);
    assert_eq!(host.changed.take(), [TREE]);
    sockets.route(&(), &delete(5), false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused": {"refusal": "unknown_session"}})
    );
}

/// Changes `field` of the connection saved on the socket.
fn resave(sockets: &HomeSockets<Host>, field: &str, value: Value) {
    let mut state = saved(sockets);
    state[field] = value;
    *sockets.host().attachment.borrow_mut() = Some(state.to_string());
}

/// Commits settings that admit only `principals`, as a settings write does.
fn admit(sockets: &HomeSockets<Host>, principals: &[&str]) {
    sockets
        .run(|home| {
            let revision = home.settings()?.revision;
            home.put_settings(revision, &settings(principals))
        })
        .unwrap();
}

fn ping(id: u64) -> String {
    request(id, &json!({"op": "ping"}))
}

fn pong(id: u64) -> Value {
    json!({"frame":"response","id":id,"outcome":{"ok":{"answer":"pong"}}})
}

fn closed(sockets: &HomeSockets<Host>) -> Option<(u16, String)> {
    sockets.host().closed.take()
}

#[tokio::test(flavor = "current_thread")]
async fn admissions_are_reread_after_a_settings_change_expiry_or_the_bound() {
    let revoked = Some((1008, "access revoked".to_owned()));
    // A cached admission answers until the settings change is announced.
    let sockets = sockets(json!({"generation": "1"}));
    sockets.route(&(), &ping(1), false, false).await.unwrap();
    assert_eq!(sent(&sockets), [[pong(1)]]);
    admit(&sockets, &["bob"]);
    sockets.route(&(), &ping(2), false, false).await.unwrap();
    assert_eq!(sent(&sockets), [[pong(2)]]);
    sockets.settings_changed();
    sockets.route(&(), &ping(3), false, false).await.unwrap();
    assert_eq!(sent(&sockets), NOTHING);
    assert_eq!(closed(&sockets), revoked);

    // An admission is cached only until its assertion expires.
    let exp = NOW / 1000 + 1;
    let expiring = self::sockets(json!({"generation": "1", "exp": exp}));
    expiring.route(&(), &ping(1), false, false).await.unwrap();
    expiring.host().now.set(exp * 1000 - 1);
    expiring.route(&(), &ping(2), false, false).await.unwrap();
    assert_eq!(sent(&expiring), [[pong(1)], [pong(2)]]);
    expiring.host().now.set(exp * 1000);
    expiring.route(&(), &ping(3), false, false).await.unwrap();
    assert_eq!(sent(&expiring), NOTHING);
    assert_eq!(closed(&expiring), revoked);

    // The cache holds 64 identities; the 65th starts it afresh.
    let bounded = self::sockets(json!({"generation": "1"}));
    let first = NOW / 1000 + 600;
    for (id, exp) in (1..).zip(first..=first + 64) {
        resave(&bounded, "exp", json!(exp));
        bounded.route(&(), &ping(id), false, false).await.unwrap();
        assert_eq!(sent(&bounded), [[pong(id)]]);
    }
    admit(&bounded, &["bob"]);
    resave(&bounded, "exp", json!(first + 64));
    bounded.route(&(), &ping(70), false, false).await.unwrap();
    assert_eq!(sent(&bounded), [[pong(70)]]);
    resave(&bounded, "exp", json!(first));
    bounded.route(&(), &ping(71), false, false).await.unwrap();
    assert_eq!(sent(&bounded), NOTHING);
    assert_eq!(closed(&bounded), revoked);
}

#[tokio::test(flavor = "current_thread")]
async fn a_socket_is_sent_nothing_once_closed_or_past_its_output_bound() {
    const MAX: u64 = 2 * 1024 * 1024;
    // A socket that is not open is neither sent to nor closed again.
    let shut = sockets(json!({"generation": "1"}));
    shut.host().buffered.set(None);
    shut.route(&(), &ping(1), false, false).await.unwrap();
    assert_eq!(sent(&shut), NOTHING);
    assert_eq!(closed(&shut), None);

    // A send may fill the buffer to 2 MiB exactly, and no further.
    let full = Some((1008, "output queue full".to_owned()));
    let sockets = sockets(json!({"generation": "1"}));
    sockets.route(&(), &ping(1), false, false).await.unwrap();
    let bytes = sockets.host().sent.borrow()[0][0].len() as u64;
    sent(&sockets);
    sockets.host().buffered.set(Some(MAX - bytes));
    sockets.route(&(), &ping(2), false, false).await.unwrap();
    assert_eq!(sent(&sockets), [[pong(2)]]);
    sockets.host().buffered.set(Some(MAX - bytes + 1));
    sockets.route(&(), &ping(3), false, false).await.unwrap();
    assert_eq!(sent(&sockets), NOTHING);
    assert_eq!(closed(&sockets), full);

    // One send of 2 MiB fits an empty socket; a byte more closes it.
    let large = self::sockets(json!({"generation": "1"}));
    let frame = |bytes: u64| format!("\"{}\"", "x".repeat(bytes as usize - 2));
    let mut connection = serde_json::from_value(saved(&large)).unwrap();
    assert!(large.send(&(), &mut connection, &[frame(MAX)]).unwrap());
    assert_eq!(sent(&large).len(), 1);
    let mut connection = serde_json::from_value(saved(&large)).unwrap();
    assert!(!large.send(&(), &mut connection, &[frame(MAX + 1)]).unwrap());
    assert_eq!(sent(&large), NOTHING);
    assert_eq!(closed(&large), full);
}

#[tokio::test(flavor = "current_thread")]
async fn detach_ends_only_the_named_attachment() {
    let sockets = attached(None);
    let detach = |id, attachment| request(id, &json!({"op": "detach", "attachment": attachment}));
    sockets
        .route(&(), &detach(3, 7), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"not_attached"}})
    );
    assert_eq!(saved(&sockets)["node"]["attachment"], 2);
    sockets
        .route(&(), &detach(4, 2), false, false)
        .await
        .unwrap();
    assert_eq!(
        sent(&sockets),
        [[json!({"frame":"response","id":4,"outcome":{"ok":{"answer":"detached"}}})]]
    );
    assert!(saved(&sockets)["node"].is_null());
}

/// Stages `bytes` zero bytes of `blob` for `conn`, as one chunk at 0.
fn fill(sockets: &HomeSockets<Host>, conn: &str, blob: &str, bytes: i64) {
    use crate::hosted::cloud::sql::Bind::{I64, Text};
    sockets
        .run(|home| {
            home.object.sql().run(
                "INSERT INTO home_wire_upload VALUES(?1,?2,0,0,?3,zeroblob(?4))",
                &[Text(conn), Text(blob), I64(NOW), I64(bytes)],
            )?;
            Ok(())
        })
        .unwrap();
}

/// Each send's blob refusals as `id:reason`, joined.
fn blob_refusals(sockets: &HomeSockets<Host>) -> Vec<String> {
    sent(sockets)
        .iter()
        .map(|batch| {
            batch
                .iter()
                .map(|frame| {
                    assert_eq!(frame["frame"], "blob_refused");
                    format!(
                        "{}:{}",
                        frame["id"].as_str().unwrap(),
                        frame["reason"].as_str().unwrap()
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn each_upload_bound_refuses_the_chunk_past_it() {
    const MIB: i64 = 1024 * 1024;
    let sockets = attached(None);
    let push = |frame: String| {
        let sockets = &sockets;
        async move { sockets.route(&(), &frame, false, false).await.unwrap() }
    };
    let raw = |id: &str, offset: u64, data: &str| {
        json!({"frame": "blob", "id": id, "offset": offset, "data": data, "last": false})
            .to_string()
    };

    push(chunk("", 0, b"z", false)).await;
    assert_eq!(blob_refusals(&sockets), [":malformed"]);
    // Base64 without its padding is not the canonical encoding.
    push(raw("u", 0, "eg")).await;
    assert_eq!(blob_refusals(&sockets), ["u:malformed"]);

    // An offset beyond 2^53 - 1 is refused before the blob is read, so
    // the blob stays; an exact one that skips ahead discards it.
    push(chunk("o", 0, b"ab", false)).await;
    push(raw("o", 1 << 53, "eg==")).await;
    assert_eq!(blob_refusals(&sockets), ["o:malformed"]);
    assert_eq!(uploads(&sockets), 1);
    push(raw("o", (1 << 53) - 1, "eg==")).await;
    assert_eq!(blob_refusals(&sockets), ["o:malformed"]);
    assert_eq!(uploads(&sockets), 0);

    // A chunk holds 1 MiB at most.
    push(chunk("p", 0, &vec![0; 1 << 20], false)).await;
    push(chunk("q", 0, &vec![0; (1 << 20) + 1], false)).await;
    assert_eq!(blob_refusals(&sockets), ["q:malformed"]);
    assert_eq!(uploads(&sockets), 1);

    // A repeated chunk, or one after the last, discards its blob.
    push(chunk("d", 0, b"ab", false)).await;
    push(chunk("d", 0, b"ab", false)).await;
    push(chunk("l", 0, b"ab", true)).await;
    push(chunk("l", 2, b"c", false)).await;
    assert_eq!(blob_refusals(&sockets), ["d:malformed", "l:malformed"]);
    assert_eq!(uploads(&sockets), 1);
    sockets.closed(&()).unwrap();

    // A blob holds 3,932,160 bytes at most.
    let blob: usize = 3_932_160;
    fill(&sockets, "c", "big", 3_932_159);
    push(chunk("big", blob - 1, b"z", false)).await;
    push(chunk("big", blob, b"z", false)).await;
    assert_eq!(blob_refusals(&sockets), ["big:too_large"]);
    assert_eq!(uploads(&sockets), 0);

    // A connection holds 16 MiB at most; past that it loses every blob.
    fill(&sockets, "c", "f", 16 * MIB - 1);
    push(chunk("n", 0, b"z", false)).await;
    push(chunk("n", 1, b"z", false)).await;
    assert_eq!(blob_refusals(&sockets), ["n:pending_limit,f:pending_limit"]);
    assert_eq!(uploads(&sockets), 0);

    // Home holds 32 MiB at most across connections; another's stay.
    fill(&sockets, "other", "x", 32 * MIB - 1);
    push(chunk("g", 0, b"z", false)).await;
    push(chunk("g", 1, b"z", false)).await;
    assert_eq!(blob_refusals(&sockets), ["g:pending_limit"]);
    assert_eq!(uploads(&sockets), 1);
}

fn image() -> Value {
    json!({"name": "a.png", "media_type": "image/png", "bytes": "", "source_dimensions": null})
}

fn prompt(images: usize) -> Value {
    json!({"kind": "prompt", "body": {"text": "", "images": vec![image(); images]}})
}

#[tokio::test(flavor = "current_thread")]
async fn a_submission_takes_only_distinct_complete_blobs() {
    let sockets = attached(None);
    let malformed = |sockets: &HomeSockets<Host>, id: u64, blobs: &[&str]| {
        let frames = sent(sockets);
        let refused: Vec<Value> = blobs
            .iter()
            .map(|blob| json!({"frame": "blob_refused", "id": blob, "reason": "discarded"}))
            .collect();
        assert_eq!(frames.len(), 2, "{frames:?}");
        assert_eq!(frames[0], refused);
        assert_eq!(frames[1][0]["id"], id);
        assert_eq!(frames[1][0]["outcome"]["refused"]["refusal"], "malformed");
    };
    sockets
        .route(&(), &chunk("r", 0, b"img", true), false, false)
        .await
        .unwrap();
    sockets
        .route(&(), &intent(3, &prompt(2), &["r", "r"]), false, false)
        .await
        .unwrap();
    malformed(&sockets, 3, &["r", "r"]);
    sockets
        .route(&(), &chunk("i", 0, b"im", false), false, false)
        .await
        .unwrap();
    sockets
        .route(&(), &intent(4, &prompt(1), &["i"]), false, false)
        .await
        .unwrap();
    malformed(&sockets, 4, &["i"]);
    assert_eq!(uploads(&sockets), 0);
    assert!(sockets.host().submitted.borrow().is_empty());

    // Requests answered while they are decoded discard their blobs too.
    for (id, op) in [
        (
            5,
            json!({"op": "intent", "attachment": 2, "intent": prompt(1), "blobs": ["a"]}),
        ),
        (
            6,
            json!({"op": "intent", "attachment": 2, "intent": prompt(1), "blobs": ["a", "b"],
            "client_id": DRAFT}),
        ),
    ] {
        sockets
            .route(&(), &request(id, &op), false, false)
            .await
            .unwrap();
        let blobs: Vec<&str> = op["blobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|blob| blob.as_str().unwrap())
            .collect();
        malformed(&sockets, id, &blobs);
    }

    // A child's submission is refused and its blobs go.
    let child = sockets_on_child();
    child
        .route(&(), &chunk("b", 0, b"img", true), false, false)
        .await
        .unwrap();
    child
        .route(&(), &intent(7, &prompt(1), &["b"]), false, false)
        .await
        .unwrap();
    assert_eq!(
        sent(&child),
        [
            vec![json!({"frame": "blob_refused", "id": "b", "reason": "discarded"})],
            vec![json!({"frame": "response", "id": 7, "outcome": {"refused":
                {"refusal": "unsupported", "detail": "intent requires a root attachment"}}})],
        ]
    );
    assert_eq!(uploads(&child), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_steer_or_mail_targets_the_turn_the_root_runs() {
    let accepted = |sockets: &HomeSockets<Host>| {
        assert_eq!(tags(&sent(sockets)), [["response"], ["event"]]);
        let (request, _) = sockets.host().submitted.take().pop().unwrap();
        (format!("{:?}", request.mode), request.target_turn_id)
    };
    let steer = json!({"kind": "steer", "body": {"text": "now", "images": []}});
    // A client that saw no turn steers the one the Tree reports.
    let idle = attached(None);
    *idle.host().root_turns.borrow_mut() = vec![Some(TURN.to_owned())];
    idle.route(&(), &intent(3, &steer, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(accepted(&idle), ("Steer".to_owned(), Some(TURN.to_owned())));
    // A client shown a turn steers that one; the Tree is not asked.
    let shown = attached(Some(TURN));
    *shown.host().root_turns.borrow_mut() = vec![Some("other".to_owned())];
    shown
        .route(&(), &intent(4, &steer, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        accepted(&shown),
        ("Steer".to_owned(), Some(TURN.to_owned()))
    );

    let mail = |urgent: bool| {
        json!({"kind": "mail_topology_node", "body": {"agent_id": TREE, "message": "look",
            "urgent": urgent}})
    };
    // Mail that is not urgent follows the running turn; idle, it starts one.
    shown
        .route(&(), &intent(5, &mail(false), &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        accepted(&shown),
        ("FollowUp".to_owned(), Some(TURN.to_owned()))
    );
    for urgent in [false, true] {
        let idle = attached(None);
        idle.route(&(), &intent(6, &mail(urgent), &[]), false, false)
            .await
            .unwrap();
        assert_eq!(accepted(&idle), ("Prompt".to_owned(), None));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_failing_object_call_is_answered_refused_once() {
    let refused = |id: u64| {
        json!({"frame": "response", "id": id, "outcome": {"refused": {
            "refusal": "session_unavailable", "detail": "hosted session operation refused"}}})
    };
    // Directory and store requests.
    let sockets = sockets(json!({"generation": "1"}));
    sockets.host().fails.borrow_mut().push("runner_presence");
    let options = request(1, &json!({"op": "session_options"}));
    sockets.route(&(), &options, false, false).await.unwrap();
    assert_eq!(sent(&sockets), [[refused(1)]]);

    // Submissions, which take their blobs first.
    let sockets = attached(None);
    sockets.host().fails.borrow_mut().push("submit_session");
    sockets
        .route(&(), &chunk("b", 0, b"img", true), false, false)
        .await
        .unwrap();
    sockets
        .route(&(), &intent(2, &prompt(1), &["b"]), false, false)
        .await
        .unwrap();
    assert_eq!(sent(&sockets), [[refused(2)]]);
    assert_eq!(uploads(&sockets), 0);

    // Tree requests.
    sockets.host().fails.borrow_mut().push("new_session");
    let create = request(
        3,
        &json!({"op": "new_session", "request_id": DRAFT,
        "runner": {"name": "remote", "runner_id": "machine"}, "workspace": "/work",
        "profile": "main"}),
    );
    sockets.route(&(), &create, false, false).await.unwrap();
    assert_eq!(sent(&sockets), [[refused(3)]]);

    // Reads: a failed read is refused; a tree that fails after the answer
    // sends nothing more.
    let refresh = json!({"kind": "refresh_topology_tree"});
    sockets
        .route(&(), &intent(4, &refresh, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(sent(&sockets), [[refused(4)]]);
    sockets
        .host()
        .answer("topology", Some(json!({"tree_id": TREE})));
    sockets
        .route(&(), &intent(6, &refresh, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        sent(&sockets),
        [[
            json!({"frame":"response","id":6,"outcome":{"ok":{"answer":"accepted","duplicate":false}}})
        ]]
    );
    assert_eq!(saved(&sockets)["node"]["seq"], 5);

    // Line edits.
    sockets
        .route(
            &(),
            &intent(5, &json!({"kind": "compact"}), &[]),
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(sent(&sockets), [[refused(5)]]);
}

fn queue_view(items: &[(&str, u64, &str)]) -> Value {
    let items: Vec<_> = items
        .iter()
        .map(|(id, revision, text)| json!({"id": id, "revision": revision, "text": text}))
        .collect();
    json!({"items": items, "paused": false})
}

#[tokio::test(flavor = "current_thread")]
async fn queue_edits_reach_the_roots_line_and_the_verdict_follows_the_new_queue() {
    let sockets = attached(None);
    let host = sockets.host();
    let mut answer = queue_view(&[("q", 3, "later")]);
    answer["mark"] = json!({"generation": "1", "seq": 2});
    host.answer("queue", Some(answer));
    let edits = [
        (
            json!({"kind": "move_queued", "body": {"id": "q", "revision": 3, "new_index": 0}}),
            json!({"op": "move", "id": "q", "revision": 3, "new_index": 0}),
        ),
        (
            json!({"kind": "edit_queued", "body": {"id": "q", "revision": 2, "text": "t"}}),
            json!({"op": "edit", "id": "q", "revision": 2, "text": "t"}),
        ),
        (
            json!({"kind": "resume_queue_drain"}),
            json!({"op": "resume"}),
        ),
        (json!({"kind": "recover"}), json!({"op": "recover"})),
    ];
    for (id, (intent, edit)) in (1..).zip(edits) {
        sockets
            .route(&(), &self::intent(id, &intent, &[]), false, false)
            .await
            .unwrap();
        let (line, sent_edit) = host.edits.take().remove(0);
        assert_eq!(
            (line.as_str(), serde_json::to_value(sent_edit).unwrap()),
            ("l1", edit)
        );
        let frames = sent(&sockets);
        // After the answer the new queue is sent, every time, then the
        // item's verdict.
        let names_item = id <= 2;
        let expected: &[&[&str]] = if names_item {
            &[&["response"], &["event"], &["event"]]
        } else {
            &[&["response"], &["event"]]
        };
        assert_eq!(tags(&frames), expected, "{frames:?}");
        assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
        assert_eq!(frames[1][0]["observation"]["kind"], "queue_snapshot");
        if names_item {
            assert_eq!(frames[2][0]["observation"]["kind"], "queue_edit_applied");
        }
    }
    // A line that does not take the edit refuses it; a child cannot edit.
    host.edit_applies.set(None);
    sockets
        .route(&(), &intent(9, &edits_intent(), &[]), false, false)
        .await
        .unwrap();
    assert!(reply(&sockets)["outcome"]["refused"].is_object());
    let child = sockets_on_child();
    child
        .route(&(), &intent(9, &edits_intent(), &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&child)["outcome"]["refused"]["refusal"],
        "unsupported"
    );
}

fn edits_intent() -> Value {
    json!({"kind": "delete_queued", "body": {"id": "q", "revision": 3}})
}

#[tokio::test(flavor = "current_thread")]
async fn a_child_transcript_opens_on_the_root_and_resyncs_from_a_baseline() {
    let sockets = attached(None);
    let host = sockets.host();
    let open = |id| {
        intent(
            id,
            &json!({"kind": "open_agent_transcript",
        "body": {"agent_id": "c1"}}),
            &[],
        )
    };
    let child = json!({"frame": "event", "attachment": 2, "seq": 6});
    host.answer(
        "wire_agent",
        Some(json!({"seq": 6, "mark": "m1",
        "frames": [child.to_string()]})),
    );
    sockets.route(&(), &open(1), false, false).await.unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["event"]]);
    assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(frames[1][0], child);
    let node = &saved(&sockets)["node"];
    assert_eq!(
        (&node["seq"], &node["agent"]),
        (&json!(6), &json!({"id": "c1", "mark": "m1"}))
    );
    let (_, read) = host.object_reads.take().remove(0);
    assert_eq!(
        read,
        json!([TREE, "c1", {"attachment": 2, "generation": "1", "seq": 5,
        "mark": null}])
    );

    // An agent resync reads a baseline; a resync of another agent is unknown.
    let resync = |id, scope: Value| {
        intent(
            id,
            &json!({"kind": "resync_transcript",
        "body": {"scope": scope}}),
            &[],
        )
    };
    host.answer(
        "wire_agent",
        Some(json!({"seq": 7, "mark": "m2", "frames": []})),
    );
    sockets
        .route(&(), &resync(2, json!({"agent": "c1"})), false, false)
        .await
        .unwrap();
    assert_eq!(reply(&sockets)["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(host.object_reads.take()[0].1[2]["mark"], Value::Null);
    assert_eq!(saved(&sockets)["node"]["agent"]["mark"], "m2");
    sockets
        .route(&(), &resync(3, json!({"agent": "c2"})), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"]["refusal"],
        "unknown_node"
    );

    // A root resync reads with no cursor and applies the view.
    host.answer(
        "wire_attach",
        Some(json!({"cursor": "9", "seq": 8, "line": "l1",
        "turn": null, "baseline": true, "frames": []})),
    );
    sockets
        .route(&(), &resync(4, json!("root")), false, false)
        .await
        .unwrap();
    // The view is its own send, as the binding sent it, empty here.
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [vec!["response"], vec![]]);
    assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(host.object_reads.take()[0].1[2]["cursor"], Value::Null);
    let node = &saved(&sockets)["node"];
    assert_eq!(
        (&node["cursor"], &node["seq"], &node["baselines"]),
        (&json!("9"), &json!(8), &json!(2))
    );

    // A child gone from the tree is unknown, and the prior view stays open.
    host.answer("wire_agent", None);
    sockets.route(&(), &open(5), false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"]["refusal"],
        "unknown_node"
    );
    assert_eq!(saved(&sockets)["node"]["agent"]["id"], "c1");
}

/// Projects one live text chunk of `turn` from line `l1`.
fn text(sockets: &HomeSockets<Host>, revision: u64, turn: &str, segment: u64, text: &str) {
    let chunk = json!([{"kind": "text", "turn": turn, "segment": segment, "text": text}]);
    let kind = sockets
        .project_deltas(&format!("tree:{TREE}"), "l1", revision, &chunk.to_string())
        .unwrap();
    assert_eq!(kind, "applied");
}

#[tokio::test(flavor = "current_thread")]
async fn live_text_appends_only_the_unsent_bytes_of_its_segment() {
    let sockets = sockets(
        json!({"generation": "1", "checked": "1", "node": {"tree_id": TREE,
        "agent_id": TREE, "attachment": 2, "seq": 5, "turn": TURN, "line": "l1"}}),
    );
    let host = sockets.host();
    // The first chunk seeds a live row through a baseline read.
    host.answer(
        "wire_attach",
        Some(json!({"cursor": "1", "seq": 6, "line": "l1", "turn": TURN,
        "baseline": true, "live_bytes": 6, "frames": ["{}"]})),
    );
    text(&sockets, 1, TURN, 0, "Café");
    assert!(
        sockets
            .refresh(
                &(),
                Noted {
                    live: true,
                    ..Noted::default()
                }
            )
            .await
            .unwrap()
    );
    let (_, read) = host.object_reads.take().remove(0);
    assert_eq!(
        read[2]["seed"],
        json!({"kind": "text", "turn": TURN, "text": "Café"})
    );
    sent(&sockets);
    // The next chunks append from the bytes already sent: "Café" is 5.
    text(&sockets, 2, TURN, 0, "☕");
    sockets
        .refresh(
            &(),
            Noted {
                live: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    text(&sockets, 3, TURN, 0, "!");
    sockets
        .refresh(
            &(),
            Noted {
                live: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["event"], ["event"]]);
    let streams: Vec<_> = frames
        .iter()
        .map(|batch| batch[0]["observation"]["body"].clone())
        .collect();
    assert_eq!(
        (
            &streams[0]["offset"],
            &streams[0]["end"],
            &streams[0]["text"]
        ),
        (&json!(6), &json!(9), &json!("☕"))
    );
    assert_eq!(
        (&streams[1]["offset"], &streams[1]["end"]),
        (&json!(9), &json!(10))
    );
    assert_eq!(host.object_reads.take(), []);
    let node = &saved(&sockets)["node"];
    assert_eq!(
        (&node["liveBytes"], &node["liveOffset"], &node["live"]),
        (&json!(10), &json!(9), &json!(3))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_commit_while_a_segment_streams_seeds_the_baseline_with_it() {
    let sockets = sockets(
        json!({"generation": "1", "checked": "1", "node": {"tree_id": TREE,
        "agent_id": TREE, "attachment": 2, "seq": 5, "turn": TURN, "line": "l1"}}),
    );
    let host = sockets.host();
    text(&sockets, 1, TURN, 2, "streaming");
    host.answer(
        "wire_attach",
        Some(json!({"cursor": "4", "seq": 6, "line": "l1", "turn": TURN,
        "baseline": true, "live_bytes": 9, "frames": []})),
    );
    sockets
        .refresh(
            &(),
            Noted {
                committed: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    let (_, read) = host.object_reads.take().remove(0);
    assert_eq!(read[2]["seed"]["text"], "streaming");
    let node = &saved(&sockets)["node"];
    assert_eq!(
        (&node["liveStart"], &node["liveOffset"], &node["live"]),
        (&json!(1), &json!(9), &json!(1))
    );

    // A settled segment is left to its committed row.
    let settled =
        json!([{"kind": "text", "turn": TURN, "segment": 3, "settled": true, "text": "x"}]);
    sockets
        .project_deltas(&format!("tree:{TREE}"), "l1", 2, &settled.to_string())
        .unwrap();
    sockets
        .refresh(
            &(),
            Noted {
                committed: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(host.object_reads.take()[0].1[2]["seed"], Value::Null);
}

#[tokio::test(flavor = "current_thread")]
async fn a_model_request_wait_is_shown_once_per_change_of_its_turn() {
    let sockets = sockets(
        json!({"generation": "1", "checked": "1", "node": {"tree_id": TREE,
        "agent_id": TREE, "attachment": 2, "seq": 5, "turn": TURN, "line": "l1"}}),
    );
    let wait = |revision, chunk: Value| {
        sockets
            .project_deltas(
                &format!("tree:{TREE}"),
                "l1",
                revision,
                &json!([chunk]).to_string(),
            )
            .unwrap()
    };
    assert_eq!(
        wait(1, json!({"kind": "queued", "turn": TURN, "slots": "pro"})),
        "applied"
    );
    sockets
        .refresh(
            &(),
            Noted {
                live: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        wait(1, json!({"kind": "started", "turn": TURN})),
        "unchanged"
    );
    sockets
        .refresh(
            &(),
            Noted {
                live: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(wait(2, json!({"kind": "started", "turn": TURN})), "applied");
    sockets
        .refresh(
            &(),
            Noted {
                live: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["event"], ["event"]]);
    let kinds: Vec<_> = frames
        .iter()
        .map(|batch| (batch[0]["seq"].clone(), batch[0]["observation"].clone()))
        .collect();
    assert_eq!(
        kinds,
        [
            (
                json!(6),
                json!({"kind": "model_request_queued", "body": {"slots": "pro"}})
            ),
            (json!(7), json!({"kind": "model_request_started"})),
        ]
    );
    assert_eq!(wait(3, json!({"kind": "queued", "turn": TURN})), "refused");
}

#[tokio::test(flavor = "current_thread")]
async fn queue_views_are_kept_by_mark_and_sent_once_each() {
    let sockets = attached(None);
    let tree = format!("tree:{TREE}");
    let view = queue_view(&[("q", 1, "later")]).to_string();
    let mark =
        |generation: &str, seq: u64| json!({"generation": generation, "seq": seq}).to_string();
    assert_eq!(
        sockets.queue_changed(&tree, "l1", &mark("2", 1), &view),
        "applied"
    );
    // A stale mark is not kept; an unreadable one, or view, is refused.
    assert_eq!(
        sockets.queue_changed(&tree, "l1", &mark("1", 9), &view),
        "unchanged"
    );
    assert_eq!(
        sockets.queue_changed(&tree, "l1", &mark("x", 9), &view),
        "refused"
    );
    let unlisted = json!({"items": 1, "paused": false}).to_string();
    assert_eq!(
        sockets.queue_changed(&tree, "l1", &mark("3", 1), &unlisted),
        "refused"
    );
    sockets
        .refresh(
            &(),
            Noted {
                queue: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["event"]]);
    assert_eq!(frames[0][0]["seq"], 6);
    // The same view at a later mark is not sent again.
    assert_eq!(
        sockets.queue_changed(&tree, "l1", &mark("2", 2), &view),
        "applied"
    );
    sockets
        .refresh(
            &(),
            Noted {
                queue: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(sent(&sockets), NOTHING);
    // A closed line's view goes with it.
    sockets.forget_live(&tree, Some("l1"));
    assert_eq!(
        sockets.queue_changed(&tree, "l1", &mark("1", 1), &view),
        "applied"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_refresh_is_retried_by_the_alarm_and_a_woken_one_sends_everything() {
    // A connection last refreshed in another generation of Home woke.
    let sockets = sockets(
        json!({"generation": "1", "checked": "0", "node": {"tree_id": TREE,
        "agent_id": TREE, "attachment": 2, "seq": 5, "turn": null, "line": "l1"}}),
    );
    let host = sockets.host();
    // The baseline read fails: the refresh is retried in 500 ms.
    assert!(!sockets.refresh(&(), Noted::default()).await.unwrap());
    assert_eq!(saved(&sockets)["retry"], NOW + 500);
    assert_eq!(host.armed.take(), [NOW + 500]);
    // Nothing is due before then, and the generation is still unchecked.
    host.answer(
        "wire_attach",
        Some(json!({"cursor": "3", "seq": 6, "line": "l1",
        "baseline": true, "frames": []})),
    );
    host.now.set(NOW + 500);
    assert!(sockets.refresh(&(), Noted::default()).await.unwrap());
    let state = saved(&sockets);
    assert!(state.get("retry").is_none(), "{state}");
    assert_eq!(state["checked"], sockets.home.generation().to_string());
    assert_eq!(state["node"]["cursor"], "3");
    assert!(!sockets.refresh(&(), Noted::default()).await.unwrap());
}
