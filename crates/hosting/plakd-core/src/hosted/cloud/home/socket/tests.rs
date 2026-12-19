#![allow(clippy::unwrap_used, reason = "unit tests")]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use plakd_wire_types::HostedSettings;
use rusqlite::Connection as Sqlite;
use serde_json::{Value, json};

use super::super::wire::GatewayAccount;
use super::super::{DirectoryProjection, Home, PairingChange, PairingProof, RunnerPin};
use super::{Connection, HomeBinding, HomeHost, HomeSockets};
use crate::hosted::cloud::Stream;
use crate::hosted::cloud::line::actor::LocalFuture;
use crate::hosted::cloud::sql::{Database, NativeDatabase};

const NOW: i64 = 1_800_000_000_000;

/// One socket whose attachment crosses as JSON text, as on the platform.
struct Host {
    database: NativeDatabase,
    now: Cell<i64>,
    attachment: RefCell<Option<String>>,
    buffered: Cell<Option<u64>>,
    sent: RefCell<Vec<Value>>,
    closed: RefCell<Option<(u16, String)>>,
    changed: RefCell<Vec<String>>,
    presence: BTreeMap<String, bool>,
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

    fn attachment(&self, (): &()) -> Option<Connection> {
        serde_json::from_str(self.attachment.borrow().as_deref()?).ok()
    }

    fn save(&self, (): &(), connection: &Connection) {
        *self.attachment.borrow_mut() = Some(serde_json::to_string(connection).unwrap());
    }

    fn buffered(&self, (): &()) -> Option<u64> {
        self.buffered.get()
    }

    fn send(&self, (): &(), frames: &[String]) {
        let mut sent = self.sent.borrow_mut();
        sent.extend(
            frames
                .iter()
                .map(|frame| serde_json::from_str(frame).unwrap()),
        );
    }

    fn close(&self, (): &(), code: u16, reason: &str) {
        *self.closed.borrow_mut() = Some((code, reason.to_owned()));
        self.buffered.set(None);
    }
}

impl HomeBinding for Host {
    fn directory_changed(&self, tree: &str) {
        self.changed.borrow_mut().push(tree.to_owned());
    }

    fn runner_presence(
        &self,
    ) -> LocalFuture<'_, crate::hosted::cloud::Result<BTreeMap<String, bool>>> {
        Box::pin(async { Ok(self.presence.clone()) })
    }

    fn option_accounts(
        &self,
    ) -> LocalFuture<'_, crate::hosted::cloud::Result<Option<Vec<GatewayAccount>>>> {
        Box::pin(async { Ok(None) })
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
    };
    HomeSockets::new(Rc::new(home), host, "build".to_owned())
}

fn saved(sockets: &HomeSockets<Host>) -> Value {
    serde_json::from_str(sockets.host().attachment.borrow().as_deref().unwrap()).unwrap()
}

fn sent(sockets: &HomeSockets<Host>) -> Vec<Value> {
    sockets.host().sent.take()
}

fn request(id: u64, op: &Value) -> String {
    json!({"frame": "request", "id": id, "op": op}).to_string()
}

#[tokio::test(flavor = "current_thread")]
async fn hello_welcomes_once_and_a_refused_hello_stays_unadmitted() {
    let sockets = sockets(json!({}));
    let hello =
        json!({"frame": "hello", "proto": 14, "binary_id": "client", "caps": []}).to_string();
    assert!(sockets.route(&(), &hello, true).await.unwrap());
    let welcome = &sent(&sockets)[0];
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
    assert!(refused.route(&(), "{}", true).await.unwrap());
    assert_eq!(sent(&refused)[0]["frame"], "refused");
    assert_eq!(*refused.host().closed.borrow(), Some((1008, String::new())));
    // The binding reads an unadmitted connection as `generation === null`.
    let state = saved(&refused);
    assert!(state["generation"].is_null() && state.get("generation").is_some());
}

#[tokio::test(flavor = "current_thread")]
async fn a_late_hello_is_refused_and_closed() {
    let sockets = sockets(json!({}));
    sockets.hello_timeout(&()).unwrap();
    let refused = &sent(&sockets)[0];
    assert_eq!(refused["frame"], "refused");
    assert_eq!(*sockets.host().closed.borrow(), Some((1008, String::new())));
}

#[tokio::test(flavor = "current_thread")]
async fn watch_answers_then_sends_the_first_directory_and_refuses_a_second() {
    let sockets = sockets(json!({"generation": "1", "next": 4}));
    let watch = json!({"op": "watch_sessions", "include_archived": true});
    assert!(
        sockets
            .route(&(), &request(7, &watch), false)
            .await
            .unwrap()
    );
    let frames = sent(&sockets);
    assert_eq!(
        frames[0],
        json!({"frame":"response","id":7,"outcome":{"ok":{"answer":"watching","attachment":4}}})
    );
    assert_eq!(
        (&frames[1]["attachment"], &frames[1]["seq"]),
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

    assert!(
        sockets
            .route(&(), &request(8, &watch), false)
            .await
            .unwrap()
    );
    assert_eq!(
        sent(&sockets)[0]["outcome"],
        json!({"refused":{"refusal":"one_in_flight"}})
    );
    let unwatch = |attachment| json!({"op": "unwatch_sessions", "attachment": attachment});
    assert!(
        sockets
            .route(&(), &request(9, &unwatch(5)), false)
            .await
            .unwrap()
    );
    assert_eq!(
        sent(&sockets)[0]["outcome"],
        json!({"refused":{"refusal":"not_attached"}})
    );
    assert!(
        sockets
            .route(&(), &request(10, &unwatch(4)), false)
            .await
            .unwrap()
    );
    assert_eq!(
        sent(&sockets)[0]["outcome"],
        json!({"ok":{"answer":"detached"}})
    );
    assert!(saved(&sockets)["watch"].is_null());
}

#[tokio::test(flavor = "current_thread")]
async fn attachment_requests_name_the_attached_node_and_keep_its_other_fields() {
    let node = json!({"tree_id": "t", "agent_id": "t", "attachment": 3, "baselines": 2,
        "seq": 9, "agent": {"id": "c1", "mark": null}, "liveBytes": null});
    let sockets = sockets(json!({"generation": "1", "node": node}));
    let status = |attachment| json!({"op": "attachment_status", "attachment": attachment});
    assert!(
        sockets
            .route(&(), &request(5, &status(2)), false)
            .await
            .unwrap()
    );
    assert_eq!(
        sent(&sockets)[0]["outcome"],
        json!({"refused":{"refusal":"not_attached"}})
    );
    assert!(
        sockets
            .route(&(), &request(6, &status(3)), false)
            .await
            .unwrap()
    );
    let frames = sent(&sockets);
    assert_eq!(frames[1]["request_id"], 6);
    assert_eq!(frames[1]["baselines_sent"], 2);

    let close = json!({"op": "intent", "attachment": 3, "blobs": [],
        "intent": {"kind": "close_agent_transcript"}});
    assert!(
        sockets
            .route(&(), &request(11, &close), false)
            .await
            .unwrap()
    );
    assert_eq!(sent(&sockets)[0]["outcome"]["ok"]["answer"], "accepted");
    let mut expected = node.clone();
    expected["agent"] = Value::Null;
    assert_eq!(saved(&sockets)["node"], expected);

    let quit = json!({"op": "intent", "attachment": 3, "blobs": [], "intent": {"kind": "quit"}});
    assert!(
        sockets
            .route(&(), &request(12, &quit), false)
            .await
            .unwrap()
    );
    let frames = sent(&sockets);
    assert_eq!(frames[0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(
        (&frames[1]["frame"], &frames[1]["attachment"]),
        (&json!("detached"), &json!(3))
    );
    assert!(saved(&sockets)["node"].is_null());
}

#[tokio::test(flavor = "current_thread")]
async fn bye_closes_and_requests_the_binding_routes_are_left_to_it() {
    let sockets = sockets(json!({"generation": "1"}));
    let ping = request(1, &json!({"op": "ping"}));
    assert!(!sockets.route(&(), &ping, false).await.unwrap());
    assert_eq!(sent(&sockets), Vec::<Value>::new());
    let bye = json!({"frame": "bye"}).to_string();
    assert!(sockets.route(&(), &bye, false).await.unwrap());
    assert_eq!(sent(&sockets)[0]["frame"], "bye");
    assert_eq!(*sockets.host().closed.borrow(), Some((1000, String::new())));
}

#[tokio::test(flavor = "current_thread")]
async fn sends_close_a_revoked_or_flooded_connection_instead() {
    let revoked = sockets(json!({"generation": "1", "principal": "eve"}));
    let watch = request(
        1,
        &json!({"op": "watch_sessions", "include_archived": false}),
    );
    revoked.route(&(), &watch, false).await.unwrap();
    assert_eq!(sent(&revoked), Vec::<Value>::new());
    assert_eq!(
        *revoked.host().closed.borrow(),
        Some((1008, "access revoked".to_owned()))
    );

    // 8 MiB per second: 100 ms decays about 839 KB of the charge.
    let rate = 8.0 * 1024.0 * 1024.0;
    let flooded = sockets(json!({"generation": "1", "outputBytes": rate + 900_000.0,
        "outputAt": NOW - 100}));
    flooded.route(&(), &watch, false).await.unwrap();
    assert_eq!(sent(&flooded), Vec::<Value>::new());
    assert_eq!(
        *flooded.host().closed.borrow(),
        Some((1008, "output queue full".to_owned()))
    );
    // The same charge 200 ms later has decayed below the bound.
    let decayed = sockets(json!({"generation": "1", "outputBytes": rate + 900_000.0,
        "outputAt": NOW - 200}));
    decayed.route(&(), &watch, false).await.unwrap();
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
    assert!(
        sockets
            .route(&(), &rename("s1", "named"), false)
            .await
            .unwrap()
    );
    assert_eq!(
        sent(&sockets)[0]["outcome"],
        json!({"ok":{"answer":"renamed","session":"s1","title":"named"}})
    );
    assert_eq!(*sockets.host().changed.borrow(), [TREE]);

    sockets
        .route(&(), &rename("s1", "   "), false)
        .await
        .unwrap();
    assert_eq!(
        sent(&sockets)[0]["outcome"]["refused"],
        json!({"refusal":"session_lifecycle_refused","session":"s1",
            "reason":{"reason":"invalid_title","kind":"empty"}})
    );
    sockets
        .route(&(), &rename("s2", "named"), false)
        .await
        .unwrap();
    assert_eq!(
        sent(&sockets)[0]["outcome"],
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
    sockets.route(&(), &archive("s1"), false).await.unwrap();
    assert_eq!(
        sent(&sockets)[0]["outcome"],
        json!({"ok":{"answer":"archive_updated","session":"s1","archived":true}})
    );
    sockets.route(&(), &archive("s2"), false).await.unwrap();
    assert_eq!(
        sent(&sockets)[0]["outcome"],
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
    assert!(sockets.route(&(), &list, false).await.unwrap());
    assert_eq!(
        sent(&sockets)[0],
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
    assert!(sockets.route(&(), &options, false).await.unwrap());
    let reply = &sent(&sockets)[0];
    assert_eq!(reply["id"], 6);
    let runner = &reply["outcome"]["ok"]["options"]["runners"][0];
    assert_eq!(runner["runner"]["runner_id"], "m-away");
    assert_eq!(runner["status"]["reason"]["reason"], "runner_unreachable");
}
