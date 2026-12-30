use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use plakd_wire_types::HostedSettings;
use plakd_wire_types::v14;
use plakd_wire_types::views::transcript::{Lane, RowKey, TranscriptRow, TranscriptScope};
use rusqlite::Connection as Sqlite;
use serde_json::{Value, json};

use super::super::wire;
use super::super::wire::{AgentCursor, AgentRead, AttachmentRead, GatewayAccount, Viewport};
use super::super::{
    CloseNode, DirectoryProjection, Home, IngressIdentity, MessageNode, NewSession, PairingChange,
    PairingProof, RunnerPin, SessionCreation, SessionStop, StagedImageInput, StopSession,
    SubmitSession,
};
use super::{
    ForkRequest, HomeBinding, HomeHost, HomeSockets, Inbound, NodeRequest, Noted, Opened,
    ProcessStop, Submitted, Upgrade,
};
use crate::hosted::cloud::Stream;
use crate::hosted::cloud::line::QueueEdit;
use crate::hosted::cloud::line::actor::LocalFuture;
use crate::hosted::cloud::sql::{Database, NativeDatabase, Sql as _};
use crate::hosted::cloud::tree::RootAccountRequest;
use crate::hosted::cloud::{Error, Result};

const NOW: i64 = 1_800_000_000_000;
/// A root turn whose read fails.
const UNREADABLE: &str = "unreadable";

/// A socket after the first, which the host numbers from 1.
#[derive(Default)]
struct Peer {
    attachment: Option<String>,
    buffered: Option<u64>,
    sent: Vec<Vec<String>>,
    closed: Option<(u16, String)>,
}

/// A child as its Tree committed it, on the line `l2`.
struct Child {
    revision: u64,
    cursor: u64,
    turn: Option<&'static str>,
    rows: BTreeMap<RowKey, TranscriptRow>,
}

/// Sockets whose attachments cross as JSON text, as on the platform. The
/// first, socket 0, keeps its state in the fields below; the rest are
/// `peers`.
struct Host {
    database: NativeDatabase,
    now: Cell<i64>,
    attachment: RefCell<Option<String>>,
    buffered: Cell<Option<u64>>,
    /// Each send's frames as sent, one batch per send.
    sent: RefCell<Vec<Vec<String>>>,
    closed: RefCell<Option<(u16, String)>>,
    peers: RefCell<Vec<Peer>>,
    /// The tag of each socket accepted.
    accepted: RefCell<Vec<String>>,
    /// The random ids handed out.
    ids: Cell<u32>,
    /// Work spawned and not yet run.
    tasks: RefCell<Vec<LocalFuture<'static, ()>>>,
    presence: BTreeMap<String, wire::RunnerPresence>,
    /// The gateway's accounts the next read answers, and whether each is
    /// ready.
    accounts: RefCell<Option<Vec<(&'static str, bool)>>>,
    /// The root turn each read answers, the last one repeating;
    /// [`UNREADABLE`] fails the read.
    root_turns: RefCell<Vec<Option<String>>>,
    /// Whether a queue edit applies, or none when the line refuses it.
    edit_applies: Cell<Option<bool>>,
    edit_fails: Cell<bool>,
    edits: RefCell<Vec<(String, QueueEdit)>>,
    /// Each Tree request as `kind` and its JSON, answered with `tree_receipt`.
    tree_requests: RefCell<Vec<(String, Value)>>,
    tree_receipt: RefCell<Value>,
    process_stops: RefCell<Vec<Value>>,
    stop_reply: RefCell<String>,
    /// The receipt each submission is answered with.
    receipt: RefCell<Value>,
    submitted: RefCell<Vec<(SubmitSession, Vec<StagedImageInput>)>>,
    /// Each Tree or Line read, as its operation and arguments.
    object_reads: RefCell<Vec<(String, Value)>>,
    /// What each operation answers in turn, the last one repeating; an
    /// operation without one fails.
    object_answers: RefCell<BTreeMap<String, Vec<Option<Value>>>>,
    /// The Tree's revision and rows, when it renders its views itself.
    tree: RefCell<Option<(u64, BTreeMap<RowKey, TranscriptRow>)>>,
    /// The child `c1`, when the Tree renders its transcript itself.
    child: RefCell<Option<Child>>,
    /// The operations that fail: platform calls by name, Tree requests by
    /// kind.
    fails: RefCell<Vec<&'static str>>,
    /// Each alarm deadline asked for.
    armed: RefCell<Vec<i64>>,
    /// How long each Tree or Line read takes, in milliseconds.
    read_ms: Cell<i64>,
    /// Whether a queue read waits with its answer.
    queue_waits: Cell<bool>,
}

impl HomeHost for Host {
    type Database = NativeDatabase;
    type Socket = usize;

    fn database(&self) -> &NativeDatabase {
        &self.database
    }

    fn now_ms(&self) -> i64 {
        self.now.get()
    }

    fn attachment(&self, socket: &usize) -> Result<Option<String>> {
        self.fail("attachment")?;
        Ok(match *socket {
            0 => self.attachment.borrow().clone(),
            peer => self.peers.borrow()[peer - 1].attachment.clone(),
        })
    }

    fn save(&self, socket: &usize, connection: &str) -> Result<()> {
        self.fail("save")?;
        match *socket {
            0 => *self.attachment.borrow_mut() = Some(connection.to_owned()),
            peer => self.peers.borrow_mut()[peer - 1].attachment = Some(connection.to_owned()),
        }
        Ok(())
    }

    fn buffered(&self, socket: &usize) -> Result<Option<u64>> {
        self.fail("buffered")?;
        Ok(match *socket {
            0 => self.buffered.get(),
            peer => self.peers.borrow()[peer - 1].buffered,
        })
    }

    fn send(&self, socket: &usize, frames: &[String]) -> Result<()> {
        self.fail("send")?;
        match *socket {
            0 => self.sent.borrow_mut().push(frames.to_vec()),
            peer => self.peers.borrow_mut()[peer - 1].sent.push(frames.to_vec()),
        }
        Ok(())
    }

    fn close(&self, socket: &usize, code: u16, reason: &str) -> Result<()> {
        self.fail("close")?;
        let closed = Some((code, reason.to_owned()));
        match *socket {
            0 => {
                *self.closed.borrow_mut() = closed;
                self.buffered.set(None);
            }
            peer => {
                let peer = &mut self.peers.borrow_mut()[peer - 1];
                peer.closed = closed;
                peer.buffered = None;
            }
        }
        Ok(())
    }

    fn accept(&self, tag: &str) -> Result<usize> {
        self.fail("accept")?;
        self.accepted.borrow_mut().push(tag.to_owned());
        let mut peers = self.peers.borrow_mut();
        peers.push(Peer {
            buffered: Some(0),
            ..Peer::default()
        });
        Ok(peers.len())
    }

    fn random_id(&self) -> String {
        self.ids.set(self.ids.get() + 1);
        format!("id-{}", self.ids.get())
    }

    fn spawn(&self, task: LocalFuture<'static, ()>) {
        self.tasks.borrow_mut().push(task);
    }

    fn root_turn<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async {
            let mut turns = self.root_turns.borrow_mut();
            let turn = if turns.len() > 1 {
                turns.remove(0)
            } else {
                turns.first().cloned().flatten()
            };
            if turn.as_deref() == Some(UNREADABLE) {
                return Err(Error::Protocol("the root turn could not be read"));
            }
            Ok(turn)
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
            if self.edit_fails.get() {
                return Err(Error::Protocol("the line's answer was lost"));
            }
            Ok(self.edit_applies.get())
        })
    }

    fn sleep(&self, ms: u32) -> LocalFuture<'_, ()> {
        self.now.set(self.now.get() + i64::from(ms));
        // Like a timer, even a zero sleep lets other work run first.
        let mut slept = ms > 0;
        Box::pin(std::future::poll_fn(move |context| {
            if std::mem::replace(&mut slept, true) {
                return Poll::Ready(());
            }
            context.waker().wake_by_ref();
            Poll::Pending
        }))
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
        Box::pin(async move {
            if self.tree.borrow().is_none() {
                return self.object_read("wire_attach", json!([tree, agent, read]));
            }
            let request: AttachmentRead = serde_json::from_value(read.clone())?;
            let call = ("wire_attach".to_owned(), json!([tree, agent, read]));
            self.object_reads.borrow_mut().push(call);
            // What commits while the read is on its way is in its answer.
            self.sleep(0).await;
            let (revision, rows) = self.tree.borrow().clone().unwrap();
            let view = Viewport {
                scope: TranscriptScope::Root,
                revision,
                line: Some("l1".to_owned()),
                node_key: "tree:root",
                position: &revision.to_string(),
                active: Some(TURN),
                latest: None,
                rows,
                origins: BTreeMap::new(),
                cursor: 0,
                binding: None,
                usage: None,
                account: request.root_account().then(limited_account),
            };
            Ok(Some(serde_json::to_string(
                &view.render(&request).unwrap(),
            )?))
        })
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
        Box::pin(async move {
            let child = self.child.borrow();
            let Some(child) = child.as_ref() else {
                return self.object_read("wire_agent", json!([tree, agent, read]));
            };
            let request: AgentRead = serde_json::from_value(read.clone())?;
            let call = ("wire_agent".to_owned(), json!([tree, agent, read]));
            self.object_reads.borrow_mut().push(call);
            let view = Viewport {
                scope: TranscriptScope::Agent(agent.to_owned()),
                revision: child.revision,
                line: Some("l2".to_owned()),
                node_key: "tree:c1",
                position: "",
                active: None,
                latest: None,
                rows: child.rows.clone(),
                origins: BTreeMap::new(),
                cursor: child.cursor,
                binding: None,
                usage: None,
                account: None,
            };
            let at = AgentCursor {
                session: "s2",
                cursor: child.cursor,
                nested: 0,
                line: Some("l2"),
                turn: child.turn,
            };
            Ok(Some(serde_json::to_string(
                &view.render_agent(&request, at).unwrap(),
            )?))
        })
    }

    fn queue<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let read = self.object_read("queue", json!([line]));
            while self.queue_waits.get() {
                self.sleep(0).await;
            }
            read
        })
    }

    fn sockets(&self) -> Result<Vec<usize>> {
        self.fail("sockets")?;
        Ok((0..=self.peers.borrow().len()).collect())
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

    fn forget<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async move { self.object_read("forget", json!([tree])) })
    }
}

impl HomeBinding for HomeSockets<Host> {
    fn runner_presence(&self) -> LocalFuture<'_, Result<BTreeMap<String, wire::RunnerPresence>>> {
        Box::pin(async {
            self.host.fail("runner_presence")?;
            Ok(self.host.presence.clone())
        })
    }

    fn option_accounts(&self) -> LocalFuture<'_, Result<Option<Vec<GatewayAccount>>>> {
        Box::pin(async {
            Ok(self.host.accounts.take().map(|rows| {
                rows.into_iter()
                    .map(|(account, ready)| GatewayAccount {
                        account: account.to_owned(),
                        ready,
                    })
                    .collect()
            }))
        })
    }

    fn submit_session<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a SubmitSession,
        images: &'a [StagedImageInput],
    ) -> LocalFuture<'a, Result<Submitted>> {
        Box::pin(async move {
            assert_eq!(identity.principal, "ada");
            self.host.fail("submit_session")?;
            let copy = serde_json::from_value(serde_json::to_value(request)?)?;
            let images = images
                .iter()
                .map(|image| StagedImageInput {
                    name: image.name.clone(),
                    media_type: image.media_type.clone(),
                    bytes: image.bytes.clone(),
                })
                .collect();
            self.host.submitted.borrow_mut().push((copy, images));
            // The binding answers in the JSON its reservation returns.
            Ok(serde_json::from_value(self.host.receipt.borrow().clone())?)
        })
    }

    fn new_session<'a>(
        &'a self,
        conn: Option<&'a str>,
        _: &'a IngressIdentity,
        request: &'a NewSession,
    ) -> LocalFuture<'a, Result<SessionCreation>> {
        assert_eq!(conn, Some("c"));
        Box::pin(async move { self.host.tree_request("new_session", request) })
    }

    fn stop_session<'a>(
        &'a self,
        _: &'a IngressIdentity,
        request: &'a StopSession,
    ) -> LocalFuture<'a, Result<SessionStop>> {
        Box::pin(async move { self.host.tree_request("stop_session", request) })
    }

    fn node_request<'a>(
        &'a self,
        _: &'a IngressIdentity,
        kind: NodeRequest,
        request: &'a CloseNode,
    ) -> LocalFuture<'a, Result<SessionStop>> {
        Box::pin(async move { self.host.tree_request(&format!("{kind:?}"), request) })
    }

    fn message_node<'a>(
        &'a self,
        _: &'a IngressIdentity,
        request: &'a MessageNode,
    ) -> LocalFuture<'a, Result<Submitted>> {
        Box::pin(async move {
            Ok(Submitted {
                duplicate: false,
                receipt: self.host.tree_request("Message", request)?,
            })
        })
    }

    fn root_account<'a>(
        &'a self,
        _: &'a IngressIdentity,
        _: &'a str,
        tree: &'a str,
        request: &'a RootAccountRequest,
    ) -> LocalFuture<'a, Result<SessionStop>> {
        Box::pin(async move { self.host.tree_request("root_account", &(tree, request)) })
    }

    fn stop_processes<'a>(
        &'a self,
        _: &'a IngressIdentity,
        stop: &'a ProcessStop,
    ) -> LocalFuture<'a, Result<String>> {
        Box::pin(async move {
            self.host
                .process_stops
                .borrow_mut()
                .push(serde_json::to_value(stop)?);
            Ok(self.host.stop_reply.borrow().clone())
        })
    }

    fn fork<'a>(
        &'a self,
        conn: Option<&'a str>,
        identity: &'a IngressIdentity,
        request: &'a ForkRequest,
    ) -> LocalFuture<'a, Result<SessionCreation>> {
        Box::pin(async move {
            assert_eq!(conn, Some("c"));
            assert_eq!(identity.principal, "ada");
            let created = self
                .host
                .object_read("fork_session", serde_json::to_value(request)?)?;
            Ok(serde_json::from_str(&created.unwrap())?)
        })
    }

    fn release_import<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<()>> {
        Box::pin(async move {
            self.host
                .object_read("release_import", json!([tree]))
                .map(drop)
        })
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
        self.now.set(self.now.get() + self.read_ms.get());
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
fn sockets(extra: Value) -> Rc<HomeSockets<Host>> {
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
        peers: RefCell::new(Vec::new()),
        accepted: RefCell::new(Vec::new()),
        ids: Cell::new(0),
        tasks: RefCell::new(Vec::new()),
        presence: serde_json::from_value(json!({
            "away": {"runner_id":"m-away", "online":false, "roots":["/work"]}
        }))
        .unwrap(),
        accounts: RefCell::new(None),
        root_turns: RefCell::new(vec![None]),
        edit_applies: Cell::new(Some(true)),
        edit_fails: Cell::new(false),
        edits: RefCell::new(Vec::new()),
        tree_requests: RefCell::new(Vec::new()),
        tree_receipt: RefCell::new(json!({"kind": "settled", "outcome": "accepted"})),
        process_stops: RefCell::new(Vec::new()),
        stop_reply: RefCell::new("accepted".to_owned()),
        receipt: RefCell::new(json!({"kind": "settled", "outcome": "accepted"})),
        submitted: RefCell::new(Vec::new()),
        object_reads: RefCell::new(Vec::new()),
        object_answers: RefCell::new(BTreeMap::new()),
        tree: RefCell::new(None),
        child: RefCell::new(None),
        fails: RefCell::new(Vec::new()),
        armed: RefCell::new(Vec::new()),
        read_ms: Cell::new(0),
        queue_waits: Cell::new(false),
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

/// The steps of a drain, taken one at a time on a connection as saved.
impl HomeSockets<Host> {
    /// Answers `line` on `socket`: its `hello`, or a request, `duplicate`
    /// while another with its id waits.
    async fn route(&self, socket: &usize, line: &str, hello: bool, duplicate: bool) -> Result<()> {
        let mut connection = self.connection(socket)?.unwrap();
        let inbound = if hello {
            Inbound::Hello(line.to_owned())
        } else {
            let (id, request) = wire::request(line)?;
            Inbound::Request {
                id,
                request: Box::new(request),
                duplicate,
            }
        };
        self.answer(socket, &mut connection, inbound).await
    }

    /// Refreshes `socket` for the changes `noted`.
    async fn refreshed(&self, socket: &usize, noted: Noted) -> Result<bool> {
        let mut connection = self.connection(socket)?.unwrap();
        self.refresh(socket, &mut connection, noted).await
    }

    /// Refuses `socket`'s late `hello`.
    fn timeout(&self, socket: usize) -> Result<()> {
        let connection = self
            .connection(&socket)?
            .ok_or(Error::Protocol("no connection"))?;
        self.hello_timeout(&socket, connection)
    }
}

/// Runs the work spawned so far, and any it spawns, to its end.
async fn settle(sockets: &HomeSockets<Host>) {
    loop {
        let tasks = sockets.host().tasks.take();
        if tasks.is_empty() {
            return;
        }
        for task in tasks {
            task.await;
        }
    }
}

/// Opens a peer socket with socket 0's connection under another `conn`,
/// with `extra` fields over it; answers its number.
fn peer(sockets: &HomeSockets<Host>, conn: &str, extra: Value) -> usize {
    let mut state = saved(sockets);
    state["conn"] = json!(conn);
    state
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let mut peers = sockets.host().peers.borrow_mut();
    peers.push(Peer {
        attachment: Some(state.to_string()),
        buffered: Some(0),
        ..Peer::default()
    });
    peers.len()
}

/// The frames sent to `peer` since the last read, one batch per send.
fn peer_sent(sockets: &HomeSockets<Host>, peer: usize) -> Vec<Vec<Value>> {
    std::mem::take(&mut sockets.host().peers.borrow_mut()[peer - 1].sent)
        .iter()
        .map(|batch| {
            batch
                .iter()
                .map(|frame| serde_json::from_str(frame).unwrap())
                .collect()
        })
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn hello_welcomes_once_and_a_refused_hello_stays_unadmitted() {
    let sockets = sockets(json!({}));
    let hello =
        json!({"frame": "hello", "proto": 14, "binary_id": "client", "caps": []}).to_string();
    sockets.route(&0, &hello, true, false).await.unwrap();
    let welcome = &reply(&sockets);
    assert_eq!(
        (&welcome["frame"], &welcome["proto"], &welcome["binary_id"]),
        (&json!("welcome"), &json!(14), &json!("build"))
    );
    let state = saved(&sockets);
    assert_eq!(state["generation"], welcome["host_generation"].to_string());
    assert!(state.get("helloBy").is_none(), "{state}");
    assert_eq!(
        (&state["conn"], state["rate"].as_f64()),
        (&json!("c"), Some(60.0))
    );
    assert_eq!((&welcome["caps"], state.get("caps")), (&json!([]), None));

    // The answer is what both sides know, and the connection keeps it.
    let named = self::sockets(json!({}));
    let hello = json!({"frame": "hello", "proto": 14, "binary_id": "client",
        "caps": ["later", "agent_results", "agent_updates", "agent_updates"]});
    named
        .route(&0, &hello.to_string(), true, false)
        .await
        .unwrap();
    let known = json!(["agent_updates", "agent_results"]);
    assert_eq!(reply(&named)["caps"], known);
    assert_eq!(saved(&named)["caps"], known);

    let refused = self::sockets(json!({}));
    refused.route(&0, "{}", true, false).await.unwrap();
    assert_eq!(reply(&refused)["frame"], "refused");
    assert_eq!(*refused.host().closed.borrow(), Some((1008, String::new())));
    // The binding reads an unadmitted connection as `generation === null`.
    let state = saved(&refused);
    assert!(state["generation"].is_null() && state.get("generation").is_some());
}

#[tokio::test(flavor = "current_thread")]
async fn a_late_hello_is_refused_and_closed() {
    let sockets = sockets(json!({}));
    sockets.timeout(0).unwrap();
    let refused = &reply(&sockets);
    assert_eq!(refused["frame"], "refused");
    assert_eq!(*sockets.host().closed.borrow(), Some((1008, String::new())));
}

#[tokio::test(flavor = "current_thread")]
async fn oversized_directories_refuse_new_watches_and_end_only_the_affected_watch() {
    check_oversized_directory(6_000).await;
}

#[tokio::test(flavor = "current_thread")]
async fn watches_over_the_wire_limit_also_detach_or_refuse_without_retry() {
    check_oversized_directory(36_000).await;
}

async fn check_oversized_directory(count: usize) {
    let sockets = sockets(json!({"generation":"1"}));
    let watch = request(7, &json!({"op":"watch_sessions","include_archived":true}));
    sockets.route(&0, &watch, false, false).await.unwrap();
    assert_eq!(tags(&sent(&sockets)), [["response"], ["directory"]]);
    sockets
        .run(|home| {
            for n in 0..count {
                let tree = format!("t{n}");
                home.project_directory(&DirectoryProjection {
                    proto: 1,
                    stream: Stream {
                        src: format!("tree:{tree}"),
                        dst: "home".into(),
                    },
                    revision: 1,
                    body: Some(
                        json!({"session":tree,"node":{"tree_id":tree,"agent_id":"root"},
                    "workspace":"/work","runner":{"name":"runner","runner_id":"machine",
                    "workspace_root":"/work","workspace_cwd":"/work"},"status":"completed",
                    "created_at":1000,"updated_at":1000,"archived":false}),
                    ),
                })?;
            }
            Ok(())
        })
        .unwrap();
    sockets.tree_changed("t1").unwrap();
    settle(&sockets).await;
    let delta = reply(&sockets);
    assert_eq!(delta["snapshot"], false);
    assert_eq!(delta["rows"][0]["session"], "t1");
    sockets.tree_changed("removed").unwrap();
    settle(&sockets).await;
    let end = reply(&sockets);
    assert_eq!(end, json!({"frame":"detached","attachment":1}));
    serde_json::from_value::<v14::HostFrame>(end).unwrap();
    sockets.route(&0, &watch, false, false).await.unwrap();
    let refusal = reply(&sockets);
    assert_eq!(
        refusal["outcome"]["refused"]["refusal"],
        "session_unavailable"
    );
    serde_json::from_value::<v14::HostFrame>(refusal).unwrap();
    assert!(saved(&sockets)["watch"].is_null());
    assert_eq!(saved(&sockets)["next"], 2);
    assert!(sockets.host().closed.borrow().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn watch_answers_then_sends_the_first_directory_and_refuses_a_second() {
    let sockets = sockets(json!({"generation": "1", "next": 4}));
    let watch = json!({"op": "watch_sessions", "include_archived": true});
    sockets
        .route(&0, &request(7, &watch), false, false)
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
        .route(&0, &request(8, &watch), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"one_in_flight"}})
    );
    let unwatch = |attachment| json!({"op": "unwatch_sessions", "attachment": attachment});
    sockets
        .route(&0, &request(9, &unwatch(5)), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"not_attached"}})
    );
    sockets
        .route(&0, &request(10, &unwatch(4)), false, false)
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
        .route(&0, &request(5, &status(2)), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"not_attached"}})
    );
    sockets
        .route(&0, &request(6, &status(3)), false, false)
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
        .route(&0, &request(11, &close), false, false)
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
        .route(&0, &request(12, &quit), false, false)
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
    sockets.route(&0, &ping, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets),
        json!({"frame":"response","id":2,"outcome":{"ok":{"answer":"pong"}}})
    );
    let bye = json!({"frame": "bye"}).to_string();
    sockets.route(&0, &bye, false, false).await.unwrap();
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
    revoked.route(&0, &watch, false, false).await.unwrap();
    assert_eq!(sent(&revoked), NOTHING);
    assert_eq!(
        *revoked.host().closed.borrow(),
        Some((1008, "access revoked".to_owned()))
    );

    // 8 MiB per second: 100 ms decays about 839 KB of the charge.
    let rate = 8.0 * 1024.0 * 1024.0;
    let flooded = sockets(json!({"generation": "1", "outputBytes": rate + 900_000.0,
        "outputAt": NOW - 100}));
    flooded.route(&0, &watch, false, false).await.unwrap();
    assert_eq!(sent(&flooded), NOTHING);
    assert_eq!(
        *flooded.host().closed.borrow(),
        Some((1008, "output queue full".to_owned()))
    );
    // The same charge 200 ms later has decayed below the bound.
    let decayed = sockets(json!({"generation": "1", "outputBytes": rate + 900_000.0,
        "outputAt": NOW - 200}));
    decayed.route(&0, &watch, false, false).await.unwrap();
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
async fn lost_lifecycle_replies_do_not_lose_watcher_notifications() {
    for op in [
        json!({"op":"rename_session","session":"s1","title":"named"}),
        json!({"op":"archive_session","session":"s1","archived":true}),
    ] {
        for retry in [false, true] {
            let sockets = sockets(json!({"generation":"1"}));
            project(&sockets);
            let watcher = peer(
                &sockets,
                "w",
                json!({"watch":{"attachment":9,"seq":0,"include_archived":true}}),
            );
            sockets.host().fails.borrow_mut().push("send");
            if retry {
                sockets.host().fails.borrow_mut().push("sockets");
            }
            assert!(
                sockets
                    .route(&0, &request(3, &op), false, false)
                    .await
                    .is_err()
            );
            sockets.host().fails.borrow_mut().clear();
            if retry {
                assert_eq!(sockets.run(|home| home.lifecycle_work()).unwrap().len(), 1);
                sockets.retry().await.unwrap();
            }
            settle(&sockets).await;
            assert_eq!(tags(&peer_sent(&sockets, watcher)), [["directory"]]);
            assert_eq!(sockets.run(|home| home.lifecycle_work()).unwrap(), []);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn renames_and_archives_change_the_directory_and_answer_for_the_session() {
    let sockets = sockets(json!({"generation": "1"}));
    project(&sockets);
    let watcher = peer(
        &sockets,
        "w",
        json!({"watch": {"attachment": 9, "seq": 0, "include_archived": false}}),
    );
    let directory = |sockets: &HomeSockets<Host>| {
        peer_sent(sockets, watcher)
            .iter()
            .flatten()
            .filter(|frame| frame["frame"] == "directory")
            .count()
    };
    let rename = |session: &str, title: &str| {
        request(
            3,
            &json!({"op": "rename_session", "session": session, "title": title}),
        )
    };
    sockets
        .route(&0, &rename("s1", "named"), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"ok":{"answer":"renamed","session":"s1","title":"named"}})
    );
    settle(&sockets).await;
    assert_eq!(directory(&sockets), 1, "a watcher sees the rename");

    sockets
        .route(&0, &rename("s1", "   "), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"],
        json!({"refusal":"session_lifecycle_refused","session":"s1",
            "reason":{"reason":"invalid_title","kind":"empty"}})
    );
    sockets
        .route(&0, &rename("s2", "named"), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"unknown_session"}})
    );
    settle(&sockets).await;
    assert_eq!(directory(&sockets), 0, "only a rename moves the directory");

    let archive = |session: &str| {
        request(
            4,
            &json!({"op": "archive_session", "session": session, "archived": true}),
        )
    };
    sockets
        .route(&0, &archive("s1"), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"ok":{"answer":"archive_updated","session":"s1","archived":true}})
    );
    sockets
        .route(&0, &archive("s2"), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"unknown_session"}})
    );
    settle(&sockets).await;
    assert_eq!(directory(&sockets), 1, "an archive moves the directory");
}

#[tokio::test(flavor = "current_thread")]
async fn list_and_options_answer_from_the_store_and_the_bindings_runner_presence() {
    let sockets = sockets(json!({"generation": "1"}));
    let list = request(
        5,
        &json!({"op": "list_sessions", "include_archived": false}),
    );
    sockets.route(&0, &list, false, false).await.unwrap();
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
    sockets.route(&0, &options, false, false).await.unwrap();
    let reply = &reply(&sockets);
    assert_eq!(reply["id"], 6);
    let runner = &reply["outcome"]["ok"]["options"]["runners"][0];
    assert_eq!(runner["runner"]["runner_id"], "m-away");
    assert_eq!(runner["roots"], json!(["/work"]));
    assert_eq!(runner["status"]["reason"]["reason"], "runner_unreachable");
}

const TURN: &str = "00000000-0000-4000-8000-0000000000aa";
const DRAFT: &str = "00000000-0000-4000-8000-0000000000d1";

/// A connection attached to the root of `TREE`, running `turn`.
fn attached(turn: Option<&str>) -> Rc<HomeSockets<Host>> {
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
        sockets.route(&0, &frame, false, false).await.unwrap();
    }
    assert!(
        sent(&sockets).is_empty(),
        "accepted chunks are not answered"
    );
    let prompt = json!({"kind": "prompt", "body": {"text": "", "images": [
        {"name": "shot.png", "media_type": "image/png", "bytes": "", "source_dimensions": null}]}});
    sockets
        .route(&0, &intent(9, &prompt, &["b1"]), false, false)
        .await
        .unwrap();

    let (request, images) = sockets.host().submitted.take().pop().unwrap();
    assert_eq!(
        (
            request.tree_id.as_str(),
            request.request_id.as_str(),
            request.text.as_str()
        ),
        (TREE, DRAFT, "")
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
        .route(&0, &intent(3, &follow, &[]), false, false)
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
        .route(&0, &intent(4, &follow, &[]), false, false)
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
        .route(&0, &chunk(&id, 0, b"z", false), false, false)
        .await
        .unwrap();
    assert_eq!(sent(&sockets), NOTHING);
    assert_eq!(uploads(&sockets), 1);
    let long = "é".repeat(129);
    sockets
        .route(&0, &chunk(&long, 0, b"z", false), false, false)
        .await
        .unwrap();
    assert_eq!(refusal(sent(&sockets)), [format!("{long}:\"malformed\"")]);
    sockets.closed(&0).unwrap();

    // Base64 with stray bits is not the canonical encoding of any bytes.
    let stray = json!({"frame": "blob", "id": "x", "offset": 0, "data": "QR==", "last": true});
    sockets
        .route(&0, &stray.to_string(), false, false)
        .await
        .unwrap();
    assert_eq!(refusal(sent(&sockets)), ["x:\"malformed\""]);

    // A gap discards what the blob already held.
    sockets
        .route(&0, &chunk("g", 0, b"ab", false), false, false)
        .await
        .unwrap();
    sockets
        .route(&0, &chunk("g", 5, b"cd", true), false, false)
        .await
        .unwrap();
    assert_eq!(refusal(sent(&sockets)), ["g:\"malformed\""]);
    assert_eq!(uploads(&sockets), 0);

    // An eighth pending blob is the last; a ninth drops them all.
    for blob in 0..8 {
        let id = format!("p{blob}");
        sockets
            .route(&0, &chunk(&id, 0, b"z", false), false, false)
            .await
            .unwrap();
    }
    assert_eq!(sent(&sockets), NOTHING);
    sockets
        .route(&0, &chunk("p8", 0, b"z", false), false, false)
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
        .route(&0, &chunk("b1", 0, b"img", true), false, false)
        .await
        .unwrap();
    let image =
        json!({"name": "", "media_type": "image/png", "bytes": "", "source_dimensions": null});
    let steer = json!({"kind": "steer", "body": {"text": "now", "images": [image]}});
    // No turn to steer: the root runs none.
    sockets
        .route(&0, &intent(4, &steer, &["b1"]), false, false)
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
        json!({"refusal":"session_unavailable","detail":"steering requires a running turn"})
    );
    assert_eq!(uploads(&sockets), 0);
    assert!(sockets.host().submitted.borrow().is_empty());

    // A submission on another attachment is not attached.
    sockets
        .route(&0, &chunk("b2", 0, b"img", true), false, false)
        .await
        .unwrap();
    let other = request(
        5,
        &json!({"op": "intent", "attachment": 7, "client_id": DRAFT,
        "intent": {"kind": "prompt", "body": {"text": "", "images": [image]}}, "blobs": ["b2"]}),
    );
    sockets.route(&0, &other, false, false).await.unwrap();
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
async fn mail_to_the_root_is_a_submission_and_to_a_sub_agent_a_message() {
    let sockets = attached(Some(TURN));
    let mail = |target: &str, urgent: bool| {
        json!({"kind": "mail_topology_node", "body": {"agent_id": target, "message": "look",
            "urgent": urgent}})
    };
    sockets
        .route(&0, &intent(6, &mail("c1", true), &[]), false, false)
        .await
        .unwrap();
    assert_eq!(reply(&sockets)["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(sockets.host().submitted.borrow().len(), 0);
    let (kind, message) = sockets.host().tree_requests.take().pop().unwrap();
    // The client's id names the message, whichever connection sends it.
    assert_eq!(kind, "Message");
    assert_eq!(
        message,
        json!({"request_id": DRAFT, "tree_id": TREE, "target": "c1", "text": "look"})
    );
    // An agent that can never run again refuses with the reason.
    *sockets.host().tree_receipt.borrow_mut() = json!({"kind": "rejected",
        "code": "followup_workspace_gone", "message": "its copy is gone"});
    sockets
        .route(&0, &intent(60, &mail("c1", true), &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"],
        json!({"refusal": "mail_refused", "detail": "its copy is gone"})
    );
    sockets
        .route(&0, &intent(7, &mail(TREE, true), &[]), false, false)
        .await
        .unwrap();
    let (mailed, _) = sockets.host().submitted.take().pop().unwrap();
    assert_eq!(
        serde_json::to_value(&mailed).unwrap()["mode"],
        json!("steer")
    );
    assert_eq!(mailed.mail, Some(true));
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
    sockets.route(&0, &anonymous, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"]["refusal"],
        "malformed"
    );

    let anonymous = request(
        10,
        &json!({"op": "intent", "attachment": 2, "blobs": [], "intent": mail("c1", false)}),
    );
    sockets.route(&0, &anonymous, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"]["refusal"],
        "malformed"
    );

    let child = sockets_on_child();
    child
        .route(&0, &intent(9, &mail(TREE, false), &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&child)["outcome"]["refused"],
        json!({"refusal":"unsupported","detail":"intent requires a root attachment"})
    );
}

/// The connection of `of`, whose client offered `root_account`.
fn offers_account(of: &HomeSockets<Host>) -> Rc<HomeSockets<Host>> {
    let mut state = saved(of);
    state["caps"] = json!(["root_account"]);
    sockets(state)
}

fn sockets_on_child() -> Rc<HomeSockets<Host>> {
    sockets(
        json!({"generation": "1", "node": {"tree_id": TREE, "agent_id": "c1",
        "attachment": 2, "seq": 0, "turn": null}}),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn a_closed_connection_and_expired_uploads_leave_no_chunks() {
    let sockets = attached(None);
    sockets
        .route(&0, &chunk("b1", 0, b"img", false), false, false)
        .await
        .unwrap();
    sockets.closed(&0).unwrap();
    assert_eq!(uploads(&sockets), 0);

    sockets
        .route(&0, &chunk("b2", 0, b"img", false), false, false)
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
        .route(&0, &chunk("b1", 0, b"img", false), false, false)
        .await
        .unwrap();
    *unreadable.host().attachment.borrow_mut() = Some(json!({"conn": "c"}).to_string());
    assert!(unreadable.route(&0, &ping, false, false).await.is_err());
    assert!(unreadable.timeout(0).is_err());
    assert_eq!(sent(&unreadable), NOTHING);
    assert_eq!(*unreadable.host().closed.borrow(), None);
    unreadable.closed(&0).unwrap();
    assert_eq!(uploads(&unreadable), 0);

    let platform = sockets(json!({"generation": "1"}));
    platform.host().fails.borrow_mut().push("attachment");
    assert!(platform.route(&0, &ping, false, false).await.is_err());
    assert!(platform.closed(&0).is_err());

    // A request whose refusal cannot be sent either fails, with what it
    // changed saved first.
    let unsent = sockets(json!({"generation": "1"}));
    unsent.host().fails.borrow_mut().push("send");
    assert!(unsent.route(&0, &ping, false, false).await.is_err());
    assert!(saved(&unsent)["outputBytes"].as_f64().unwrap() > 0.0);

    // A connection that cannot be saved fails after its answer.
    let unsaved = sockets(json!({"generation": "1"}));
    unsaved.host().fails.borrow_mut().push("save");
    assert!(unsaved.route(&0, &ping, false, false).await.is_err());
    assert_eq!(sent(&unsaved), [[answer]]);
    let hello =
        json!({"frame": "hello", "proto": 14, "binary_id": "client", "caps": []}).to_string();
    assert!(unsaved.route(&0, &hello, true, false).await.is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn an_attach_naming_no_node_keeps_its_full_request_id() {
    let sockets = sockets(json!({"generation": "1"}));
    let attach = json!({"frame": "request", "id": u64::MAX,
        "op": {"op": "attach", "node": {"tree_id": "tree", "agent_id": "x".repeat(129)}}});
    sockets
        .route(&0, &attach.to_string(), false, false)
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
            .route(&0, &new_session(conflict), false, false)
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
        .route(&0, &intent(5, &long, &[]), false, false)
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
    sockets.route(&0, &stop, false, false).await.unwrap();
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
    sockets.route(&0, &stop, false, false).await.unwrap();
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
    sockets.host().stop_reply.replace("unknown".into());
    sockets
        .route(
            &0,
            &request(3, &json!({"op": "stop_session", "session": "s1"})),
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(reply(&sockets)["outcome"]["ok"]["runner_pending"], true);
    assert!(sockets.host().tree_requests.borrow().is_empty());
    assert_eq!(sockets.host().process_stops.take().len(), 1);

    sockets
        .route(
            &0,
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
    let other = peer(&sockets, "p", json!({}));
    let unrelated = peer(
        &sockets,
        "q",
        json!({"node": {"tree_id": "other", "agent_id": "other", "attachment": 3, "seq": 0,
            "turn": null}}),
    );
    sockets
        .route(
            &0,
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
    settle(&sockets).await;
    assert_eq!(
        peer_sent(&sockets, other),
        [[json!({"frame": "detached", "attachment": 2})]]
    );
    assert_eq!(peer_sent(&sockets, unrelated), NOTHING);
}

#[tokio::test(flavor = "current_thread")]
async fn an_idle_interrupt_withdraws_the_unstarted_prompt() {
    let sockets = attached(None);
    let interrupt = json!({"kind": "interrupt"});
    sockets
        .route(&0, &intent(6, &interrupt, &[]), false, false)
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
    busy.route(&0, &intent(9, &interrupt, &[]), false, false)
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
        .route(&0, &intent(9, &close, &[]), false, false)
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
            &0,
            &intent(10, &json!({"kind": "stop_all_topology"}), &[]),
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"out_of_reach"}})
    );
    let (kind, request) = sockets.host().tree_requests.take().pop().unwrap();
    assert_eq!(
        (kind.as_str(), &request["target"]),
        ("StopAll", &json!(TREE))
    );

    let child = sockets_on_child();
    child
        .route(&0, &intent(9, &close, &[]), false, false)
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
        (
            "refused",
            json!({"refused":{"refusal":"session_unavailable",
            "detail":"hosted session operation refused"}}),
        ),
    ] {
        *sockets.host().stop_reply.borrow_mut() = kind.to_owned();
        sockets
            .route(&0, &intent(9, &stop, &[]), false, false)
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
    sockets.route(&0, &create, false, false).await.unwrap();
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
    *sockets.host().tree_receipt.borrow_mut() =
        json!({"kind": "created", "tree_id": TREE, "session_id": "s1"});
    let created = json!({"ok":{"answer":"created","session":"s1",
        "node":{"tree_id":TREE,"agent_id":TREE},"environment":"host"}});
    let create = |extra: Value| {
        let mut op = json!({"op": "new_session", "request_id": DRAFT,
            "runner": {"name": "remote", "runner_id": "machine"}, "workspace": "/work"});
        op.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        request(9, &op)
    };
    sockets
        .route(&0, &create(json!({"profile": "main"})), false, false)
        .await
        .unwrap();
    assert_eq!(reply(&sockets)["outcome"], created);
    // A placement-only request reaches Home exactly as before.
    assert_eq!(
        sockets.host().tree_requests.take().pop().unwrap().1,
        json!({"request_id": DRAFT, "runner": {"name": "remote", "runner_id": "machine"},
            "workspace": "/work", "profile": "main"})
    );
    let chosen = json!({"accounts": [{"kind": "claude", "account": "claude/work"}],
        "template": "coder", "model": {"account": "claude", "model": "claude-sonnet-5"}});
    sockets
        .route(&0, &create(chosen), false, false)
        .await
        .unwrap();
    assert_eq!(reply(&sockets)["outcome"], created);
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
        .route(&0, &intent(7, &stop, &[]), false, false)
        .await
        .unwrap();
    let accepted = json!({"ok":{"answer":"accepted","duplicate":false}});
    assert_eq!(reply(&sockets)["outcome"], accepted);
    assert_eq!(
        sockets.host().process_stops.take(),
        [json!({"tree_id": TREE, "agent": null, "id": "l:p1", "interrupt": true})]
    );
    let interrupt = json!({"kind": "interrupt_topology_node", "body": {"agent_id": "c1"}});
    sockets
        .route(&0, &intent(8, &interrupt, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(reply(&sockets)["outcome"], accepted);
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
        .route(&0, &intent(7, &refresh, &[]), false, false)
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
        .route(&0, &intent(8, &refresh, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"unknown_node"}})
    );
    sockets.host().object_answers.borrow_mut().clear();
    sockets
        .route(&0, &intent(9, &refresh, &[]), false, false)
        .await
        .unwrap();
    assert!(reply(&sockets)["outcome"]["refused"].is_object());
    let other = json!({"op": "intent", "attachment": 9, "blobs": [], "intent": refresh});
    sockets
        .route(&0, &request(10, &other), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"not_attached"}})
    );
    assert_eq!(saved(&sockets)["node"]["seq"], 6);
}

/// One agent below the root of a Tree's topology answer.
fn node(id: String, status: &str, ended: Option<u64>, prompt: usize, about: usize) -> Value {
    json!({"runner": {"name": "mac", "runner_id": "mac-runner"}, "agent_id": id,
            "parent_agent_id": "root", "depth": 1, "status": status, "attempt_status": null,
            "attempt_seq": null, "attempt_id": null, "attempts": [], "tier": "mutate",
            "description": "é".repeat(about / 2), "prompt": "p".repeat(prompt),
            "workspace_path": "/checkout", "workspace_mode": "inherit", "workspace_status": null,
            "candidate_id": null, "blocked": null, "usage": null, "active_turn": false,
            "live_progress": null, "unread_mail": 0, "has_session": true, "template": "builder",
            "model_account": "claude", "model_tuple": "model", "model_effort": null,
            "turns": null, "started_at_unix": null, "ended_at_unix": ended,
            "recovery_abandoned": false, "fault": null, "waiting_on": null,
            "dormancy": {"parked": false, "conversation_retired": false,
                "workspace_reclaimed": false, "closed": status == "closed"},
            "interrupt_cause": null, "continuation": null})
}

/// Rows refuse fields they do not know, so only a client that named
/// `agent_results` is told what became of an agent's result.
#[tokio::test(flavor = "current_thread")]
async fn only_a_client_that_asked_is_told_what_became_of_a_result() {
    let sockets = attached(None);
    let new = peer(&sockets, "new", json!({"caps": ["agent_results"]}));
    let old = peer(&sockets, "old", json!({"caps": ["agent_updates"]}));
    let mut tree = topology_tree(3);
    let mut agent = node("c1".to_owned(), "completed", Some(5), 0, 4);
    agent["result"] = json!("conflicts");
    tree["nodes"] = json!([agent]);
    sockets.host().answer("topology", Some(tree));
    for (socket, result) in [(new, Some(&json!("conflicts"))), (old, None)] {
        let ask = intent(1, &json!({"kind": "refresh_topology_tree"}), &[]);
        sockets.route(&socket, &ask, false, false).await.unwrap();
        let sent = peer_sent(&sockets, socket).concat();
        let node = &sent[1]["observation"]["body"]["nodes"][0];
        assert_eq!(
            (&node["agent_id"], node.get("result")),
            (&json!("c1"), result)
        );
    }
}

/// A tree over the frame bound still reaches the client: without prompts and
/// long descriptions, then without the settled agents that matter least: the
/// closed before the completed before the failed, the first to end first.
#[tokio::test(flavor = "current_thread")]
async fn a_tree_too_large_for_a_frame_is_sent_without_what_no_client_needs() {
    // Settled agents are listed in the reverse of the order they ended in.
    let settled = |status: &'static str, count: u64, prompt: usize| {
        let ended = (1..=count).rev();
        ended.map(move |at| node(format!("{status}{at}"), status, Some(at), prompt, 40))
    };
    let root = |status: &str| {
        let mut root = node("root".to_owned(), status, None, 0, 0);
        root["parent_agent_id"] = Value::Null;
        root["depth"] = json!(0);
        std::iter::once(root)
    };
    let open = |count: u64, about: usize| {
        (0..count).map(move |at| node(format!("o{at}"), "running", None, 4_096, about))
    };
    for (nodes, dropped, prompts) in [
        (
            open(1, 40)
                .chain(settled("closed", 100, 4_096))
                .collect::<Vec<_>>(),
            "",
            true,
        ),
        (
            open(1, 40).chain(settled("closed", 400, 4_096)).collect(),
            "",
            false,
        ),
        (open(65, 60_000).collect(), "", false),
        (
            open(64, 60_000)
                .chain(root("closed"))
                .chain(settled("completed", 20, 0))
                .chain(settled("closed", 5_000, 0))
                .collect(),
            "closed",
            false,
        ),
        (
            open(64, 60_000)
                .chain(root("recovery_required"))
                .chain(settled("failed", 20, 0))
                .chain(settled("closed", 20, 0))
                .chain(settled("completed", 5_000, 0))
                .collect(),
            "completed",
            false,
        ),
        (
            root("completed")
                .chain(settled("completed", 20, 0))
                .chain(settled("interrupted", 5_000, 0))
                .collect(),
            "interrupted",
            false,
        ),
    ] {
        let count = nodes.len();
        let sockets = attached(None);
        let mut tree = topology_tree(4);
        tree["nodes"] = json!(nodes);
        sockets.host().answer("topology", Some(tree));
        let refresh = json!({"kind": "refresh_topology_tree"});
        sockets
            .route(&0, &intent(7, &refresh, &[]), false, false)
            .await
            .unwrap();
        let frames = sent(&sockets);
        assert_eq!(tags(&frames), [["response"], ["event"]], "{count} agents");
        assert!(frames[1][0].to_string().len() <= 513 * 1024);
        let sent = frames[1][0]["observation"]["body"]["nodes"]
            .as_array()
            .unwrap();
        assert_eq!(sent.len() < count, !dropped.is_empty());
        assert_eq!(sent[0]["prompt"] != "", prompts);
        let ids = |nodes: &[Value], status: &str| {
            let agents = nodes
                .iter()
                .filter(|node| node["status"] == status && node["agent_id"] != "root");
            agents
                .map(|node| node["agent_id"].clone())
                .collect::<Vec<_>>()
        };
        let root = |nodes: &[Value]| nodes.iter().any(|node| node["agent_id"] == "root");
        assert_eq!(root(sent), root(&nodes));
        assert_eq!(ids(sent, "running"), ids(&nodes, "running"));
        // What matters less than those dropped is gone, what matters more is
        // all there, and of the rest those that ended last, as many as fit.
        let order = ["closed", "completed", "failed", "interrupted"];
        let last = order.iter().position(|status| *status == dropped);
        for (at, status) in order.into_iter().enumerate() {
            let (left, all) = (ids(sent, status), ids(&nodes, status));
            match last.map(|last| at.cmp(&last)) {
                Some(std::cmp::Ordering::Less) => assert!(left.is_empty(), "{status}"),
                Some(std::cmp::Ordering::Equal) => {
                    assert_eq!(left, all[..left.len()]);
                    assert!(frames[1][0].to_string().len() > 510 * 1024);
                }
                _ => assert_eq!(left, all),
            }
        }
        assert_eq!(saved(&sockets)["node"]["topologyRev"], 4);
    }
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
        .route(&0, &request(7, &older), false, false)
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
        .route(&0, &request(8, &row), false, false)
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
        .route(&0, &intent(7, &detail(&call, "s1"), &[]), false, false)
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
        .route(&0, &intent(8, &detail("c", "s1"), &[]), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["event"]]);
    assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(frames[1][0]["seq"], 7);
    assert_eq!(sockets.host().object_reads.take().len(), 1);

    let long = intent(9, &detail(&"c".repeat(129), "s1"), &[]);
    sockets.route(&0, &long, false, false).await.unwrap();
    assert!(reply(&sockets)["outcome"]["refused"].is_object());
    let elsewhere = intent(10, &detail("c", "s2"), &[]);
    sockets.route(&0, &elsewhere, false, false).await.unwrap();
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
        sockets.route(&0, &compact(id), false, false).await.unwrap();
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
    child.route(&0, &compact(9), false, false).await.unwrap();
    assert_eq!(
        reply(&child)["outcome"]["refused"]["refusal"],
        "unsupported"
    );
    let lineless = self::sockets(json!({"generation": "1", "node": {"tree_id": TREE,
        "agent_id": TREE, "attachment": 2, "seq": 0, "turn": null}}));
    lineless.route(&0, &compact(9), false, false).await.unwrap();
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
        .route(&0, &fork(1, None), false, false)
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
        .route(&0, &fork(2, None), false, false)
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
        .route(&0, &fork(3, None), false, false)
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
        .route(&0, &fork(4, Some("")), false, false)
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
        .route(&0, &fork(5, Some("acct")), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["moved"]]);
    assert_eq!(
        frames[0][0]["outcome"],
        json!({"ok": {"answer": "moved", "node": {"tree_id": fork_tree, "agent_id": fork_tree}}})
    );
    assert_eq!(
        frames[1][0],
        json!({"frame": "moved", "attachment": 2,
            "node": {"tree_id": fork_tree, "agent_id": fork_tree}, "request_id": DRAFT})
    );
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
    sockets.route(&0, &delete(1), false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused": {"refusal": "unknown_session"}})
    );
    project_listed(&sockets);

    // A busy deletion leaves every queued follow-up intact.
    host.edit_applies.set(Some(true));
    host.answer("close_for_delete", Some(json!(false)));
    host.answer("root_line", Some(json!("line:l1")));
    host.answer("deliver_now", Some(json!(false)));
    sockets.route(&0, &delete(2), false, false).await.unwrap();
    assert_eq!(reply(&sockets)["outcome"], busy);
    assert_eq!(
        host.reads(),
        ["close_for_delete", "root_line", "deliver_now"]
    );
    assert_eq!(host.edits.take(), []);

    // An idle line can still have a busy tree. Poll for five seconds.
    host.answer("deliver_now", Some(json!(true)));
    sockets.route(&0, &delete(3), false, false).await.unwrap();
    assert_eq!(reply(&sockets)["outcome"], busy);
    assert_eq!(host.edits.take(), []);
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
    // cannot be told to forget it or the import hold to drop; another
    // socket on it is detached and sees the directory change.
    let other = peer(
        &sockets,
        "p",
        json!({"watch": {"attachment": 9, "seq": 0, "include_archived": false}}),
    );
    host.answers(
        "close_for_delete",
        vec![Some(json!(false)), Some(json!(true))],
    );
    sockets.route(&0, &delete(4), false, false).await.unwrap();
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
    settle(&sockets).await;
    assert_eq!(
        tags(&peer_sent(&sockets, other)),
        [["detached"], ["directory"]]
    );
    sockets.route(&0, &delete(5), false, false).await.unwrap();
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
    sockets.route(&0, &ping(1), false, false).await.unwrap();
    assert_eq!(sent(&sockets), [[pong(1)]]);
    admit(&sockets, &["bob"]);
    sockets.route(&0, &ping(2), false, false).await.unwrap();
    assert_eq!(sent(&sockets), [[pong(2)]]);
    sockets.settings_changed();
    sockets.route(&0, &ping(3), false, false).await.unwrap();
    assert_eq!(sent(&sockets), NOTHING);
    assert_eq!(closed(&sockets), revoked);

    // An admission is cached only until its assertion expires.
    let exp = NOW / 1000 + 1;
    let expiring = self::sockets(json!({"generation": "1", "exp": exp}));
    expiring.route(&0, &ping(1), false, false).await.unwrap();
    expiring.host().now.set(exp * 1000 - 1);
    expiring.route(&0, &ping(2), false, false).await.unwrap();
    assert_eq!(sent(&expiring), [[pong(1)], [pong(2)]]);
    expiring.host().now.set(exp * 1000);
    expiring.route(&0, &ping(3), false, false).await.unwrap();
    assert_eq!(sent(&expiring), NOTHING);
    assert_eq!(closed(&expiring), revoked);

    // The cache holds 64 identities; the 65th starts it afresh.
    let bounded = self::sockets(json!({"generation": "1"}));
    let first = NOW / 1000 + 600;
    for (id, exp) in (1..).zip(first..=first + 64) {
        resave(&bounded, "exp", json!(exp));
        bounded.route(&0, &ping(id), false, false).await.unwrap();
        assert_eq!(sent(&bounded), [[pong(id)]]);
    }
    admit(&bounded, &["bob"]);
    resave(&bounded, "exp", json!(first + 64));
    bounded.route(&0, &ping(70), false, false).await.unwrap();
    assert_eq!(sent(&bounded), [[pong(70)]]);
    resave(&bounded, "exp", json!(first));
    bounded.route(&0, &ping(71), false, false).await.unwrap();
    assert_eq!(sent(&bounded), NOTHING);
    assert_eq!(closed(&bounded), revoked);
}

#[tokio::test(flavor = "current_thread")]
async fn a_socket_is_sent_nothing_once_closed_or_past_its_output_bound() {
    const MAX: u64 = 2 * 1024 * 1024;
    // A socket that is not open is neither sent to nor closed again.
    let shut = sockets(json!({"generation": "1"}));
    shut.host().buffered.set(None);
    shut.route(&0, &ping(1), false, false).await.unwrap();
    assert_eq!(sent(&shut), NOTHING);
    assert_eq!(closed(&shut), None);

    // A send may fill the buffer to 2 MiB exactly, and no further.
    let full = Some((1008, "output queue full".to_owned()));
    let sockets = sockets(json!({"generation": "1"}));
    sockets.route(&0, &ping(1), false, false).await.unwrap();
    let bytes = sockets.host().sent.borrow()[0][0].len() as u64;
    sent(&sockets);
    sockets.host().buffered.set(Some(MAX - bytes));
    sockets.route(&0, &ping(2), false, false).await.unwrap();
    assert_eq!(sent(&sockets), [[pong(2)]]);
    sockets.host().buffered.set(Some(MAX - bytes + 1));
    sockets.route(&0, &ping(3), false, false).await.unwrap();
    assert_eq!(sent(&sockets), NOTHING);
    assert_eq!(closed(&sockets), full);

    // One send of 2 MiB fits an empty socket; a byte more closes it.
    let large = self::sockets(json!({"generation": "1"}));
    let frame = |bytes: u64| format!("\"{}\"", "x".repeat(bytes as usize - 2));
    let mut connection = serde_json::from_value(saved(&large)).unwrap();
    assert!(large.send(&0, &mut connection, &[frame(MAX)]).unwrap());
    assert_eq!(sent(&large).len(), 1);
    let mut connection = serde_json::from_value(saved(&large)).unwrap();
    assert!(!large.send(&0, &mut connection, &[frame(MAX + 1)]).unwrap());
    assert_eq!(sent(&large), NOTHING);
    assert_eq!(closed(&large), full);
}

#[tokio::test(flavor = "current_thread")]
async fn detach_ends_only_the_named_attachment() {
    let sockets = attached(None);
    let detach = |id, attachment| request(id, &json!({"op": "detach", "attachment": attachment}));
    sockets
        .route(&0, &detach(3, 7), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"not_attached"}})
    );
    assert_eq!(saved(&sockets)["node"]["attachment"], 2);
    sockets
        .route(&0, &detach(4, 2), false, false)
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
async fn an_empty_nonfinal_chunk_discards_its_blob() {
    let sockets = attached(None);
    for frame in [chunk("b", 0, b"a", false), chunk("b", 1, b"", false)] {
        sockets.route(&0, &frame, false, false).await.unwrap();
    }
    assert_eq!(blob_refusals(&sockets), ["b:malformed"]);
    assert_eq!(uploads(&sockets), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn each_upload_bound_refuses_the_chunk_past_it() {
    const MIB: i64 = 1024 * 1024;
    let sockets = attached(None);
    let push = |frame: String| {
        let sockets = &sockets;
        async move { sockets.route(&0, &frame, false, false).await.unwrap() }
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
    sockets.closed(&0).unwrap();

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
        .route(&0, &chunk("r", 0, b"img", true), false, false)
        .await
        .unwrap();
    sockets
        .route(&0, &intent(3, &prompt(2), &["r", "r"]), false, false)
        .await
        .unwrap();
    malformed(&sockets, 3, &["r", "r"]);
    sockets
        .route(&0, &chunk("i", 0, b"im", false), false, false)
        .await
        .unwrap();
    sockets
        .route(&0, &intent(4, &prompt(1), &["i"]), false, false)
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
            .route(&0, &request(id, &op), false, false)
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
        .route(&0, &chunk("b", 0, b"img", true), false, false)
        .await
        .unwrap();
    child
        .route(&0, &intent(7, &prompt(1), &["b"]), false, false)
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
    idle.route(&0, &intent(3, &steer, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(accepted(&idle), ("Steer".to_owned(), Some(TURN.to_owned())));
    // A client shown a turn steers that one; the Tree is not asked.
    let shown = attached(Some(TURN));
    *shown.host().root_turns.borrow_mut() = vec![Some("other".to_owned())];
    shown
        .route(&0, &intent(4, &steer, &[]), false, false)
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
        .route(&0, &intent(5, &mail(false), &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        accepted(&shown),
        ("FollowUp".to_owned(), Some(TURN.to_owned()))
    );
    for urgent in [false, true] {
        let idle = attached(None);
        idle.route(&0, &intent(6, &mail(urgent), &[]), false, false)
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
    sockets.route(&0, &options, false, false).await.unwrap();
    assert_eq!(sent(&sockets), [[refused(1)]]);

    // Submissions, which take their blobs first.
    let sockets = attached(None);
    sockets.host().fails.borrow_mut().push("submit_session");
    sockets
        .route(&0, &chunk("b", 0, b"img", true), false, false)
        .await
        .unwrap();
    sockets
        .route(&0, &intent(2, &prompt(1), &["b"]), false, false)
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
    sockets.route(&0, &create, false, false).await.unwrap();
    assert_eq!(sent(&sockets), [[refused(3)]]);

    // Reads: a failed read is refused; a tree that fails after the answer
    // sends nothing more.
    let refresh = json!({"kind": "refresh_topology_tree"});
    sockets
        .route(&0, &intent(4, &refresh, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(sent(&sockets), [[refused(4)]]);
    sockets
        .host()
        .answer("topology", Some(json!({"tree_id": TREE})));
    sockets
        .route(&0, &intent(6, &refresh, &[]), false, false)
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
            &0,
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
            .route(&0, &self::intent(id, &intent, &[]), false, false)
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
    host.edit_applies.set(Some(false));
    sockets
        .route(
            &0,
            &intent(8, &json!({"kind":"resume_queue_drain"}), &[]),
            false,
            false,
        )
        .await
        .unwrap();
    assert!(reply(&sockets)["outcome"]["refused"].is_object());
    host.edit_applies.set(None);
    sockets
        .route(&0, &intent(9, &edits_intent(), &[]), false, false)
        .await
        .unwrap();
    assert!(reply(&sockets)["outcome"]["refused"].is_object());
    let child = sockets_on_child();
    child
        .route(&0, &intent(9, &edits_intent(), &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&child)["outcome"]["refused"]["refusal"],
        "unsupported"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_queue_answer_follows_the_new_queue_and_says_what_became_of_the_edit() {
    let sockets = sockets(json!({"caps": ["queue_answers"], "extensions": true,
        "generation": "1", "node": {"tree_id": TREE, "agent_id": TREE,
        "attachment": 2, "seq": 5, "turn": null, "baselines": 1, "line": "l1"}}));
    let host = sockets.host();
    let changed = json!({"refused": {"refusal": "queue_item_changed"}});
    let unavailable =
        |detail| json!({"refused": {"refusal": "session_unavailable", "detail": detail}});
    let refused = unavailable("hosted session operation refused");
    // The edit names revision 3.
    for (id, applies, now, outcome) in [
        (
            1,
            true,
            4,
            json!({"ok": {"answer": "accepted", "duplicate": false}}),
        ),
        (2, false, 4, changed),
        (3, false, 3, refused),
    ] {
        host.edit_applies.set(Some(applies));
        let mut queue = queue_view(&[("p", 3, "other"), ("q", now, "later")]);
        queue["mark"] = json!({"generation": "1", "seq": id});
        host.answer("queue", Some(queue));
        let edit = intent(id, &edits_intent(), &[]);
        sockets.route(&0, &edit, false, false).await.unwrap();
        let frames = sent(&sockets);
        assert_eq!(tags(&frames), [["event"], ["response"]], "{frames:?}");
        let queue = &frames[0][0]["observation"];
        assert_eq!(
            (&queue["kind"], &queue["body"]["items"][1]["revision"]),
            (&json!("queue_snapshot"), &json!(now))
        );
        assert_eq!(frames[1][0]["outcome"], outcome);
    }
    // The line may have done what it did not answer.
    host.edit_fails.set(true);
    let edit = intent(4, &edits_intent(), &[]);
    sockets.route(&0, &edit, false, false).await.unwrap();
    let outcome = &reply(&sockets)["outcome"];
    assert_eq!(
        *outcome,
        unavailable(plakd_wire_types::wire::OUTCOME_UNKNOWN)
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
    sockets.route(&0, &open(1), false, false).await.unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["event"]]);
    assert_eq!(frames[0][0]["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(frames[1][0], child);
    let node = &saved(&sockets)["node"];
    assert_eq!(
        (&node["seq"], &node["agent"]["id"], &node["agent"]["mark"]),
        (&json!(6), &json!("c1"), &json!("m1"))
    );
    let (_, read) = host.object_reads.take().remove(0);
    assert_eq!(
        read,
        json!([TREE, "c1", {"attachment": 2, "generation": "1", "seq": 5,
        "mark": null}])
    );

    let history =
        |agent: &str| json!({"op":"agent_history","agent":agent,"attachment":2,"cursor":"opaque"});
    host.answer("wire_attach", Some(json!({"frames":["{}"]})));
    sockets
        .route(&0, &request(11, &history("c1")), false, false)
        .await
        .unwrap();
    assert_eq!(host.object_reads.take()[0].1[1], "c1");
    assert_eq!(saved(&sockets)["node"]["agent_id"], TREE);
    sent(&sockets);
    sockets
        .route(&0, &request(12, &history("c2")), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"]["refusal"],
        "unknown_node"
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
        .route(&0, &resync(2, json!({"agent": "c1"})), false, false)
        .await
        .unwrap();
    assert_eq!(reply(&sockets)["outcome"]["ok"]["answer"], "accepted");
    assert_eq!(host.object_reads.take()[0].1[2]["mark"], Value::Null);
    assert_eq!(saved(&sockets)["node"]["agent"]["mark"], "m2");
    sockets
        .route(&0, &resync(3, json!({"agent": "c2"})), false, false)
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
        .route(&0, &resync(4, json!("root")), false, false)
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
    sockets.route(&0, &open(5), false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"]["refusal"],
        "unknown_node"
    );
    assert_eq!(saved(&sockets)["node"]["agent"]["id"], "c1");
}

#[test]
fn live_overflow_freezes_the_utf8_prefix_until_a_new_segment() {
    let sockets = attached(Some(TURN));
    let prefix = "a".repeat(32767);
    text(&sockets, 1, TURN, 0, &prefix);
    text(&sockets, 2, TURN, 0, &prefix);
    text(&sockets, 3, TURN, 0, "☕");
    text(&sockets, 4, TURN, 0, "x");
    let read = || {
        serde_json::from_str::<Value>(&sockets.live_deltas(&format!("tree:{TREE}"), "l1", Some(0)))
            .unwrap()
    };
    assert_eq!(read()["prefix"]["text"], prefix.repeat(2));
    assert_eq!(read()["prefix"]["start"], 1);
    text(&sockets, 5, TURN, 1, "new");
    assert_eq!(read()["prefix"]["start"], 5);
}

fn text(sockets: &HomeSockets<Host>, revision: u64, turn: &str, segment: u64, text: &str) {
    let chunk = json!([{"kind": "text", "turn": turn, "segment": segment, "text": text}]);
    let kind = sockets
        .keep_deltas(&format!("tree:{TREE}"), "l1", revision, &chunk.to_string())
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
            .refreshed(
                &0,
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
        json!({"kind": "text", "turn": TURN, "text": "Café","start":1})
    );
    sent(&sockets);
    // The next chunks append from the bytes already sent: "Café" is 5.
    text(&sockets, 2, TURN, 0, "☕");
    sockets
        .refreshed(
            &0,
            Noted {
                live: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    text(&sockets, 3, TURN, 0, "!");
    sockets
        .refreshed(
            &0,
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
        json!({"generation": "1", "checked": "1", "caps": ["row_origins"], "node": {"tree_id": TREE,
        "agent_id": TREE, "attachment": 2, "seq": 5, "turn": TURN, "line": "l1"}}),
    );
    let host = sockets.host();
    let chunk = json!([{"kind": "text", "turn": TURN, "segment": 2, "text": "streaming",
        "reply": "r1"}]);
    sockets
        .keep_deltas(&format!("tree:{TREE}"), "l1", 1, &chunk.to_string())
        .unwrap();
    host.answer(
        "wire_attach",
        Some(json!({"cursor": "4", "seq": 6, "line": "l1", "turn": TURN,
        "baseline": true, "live_bytes": 9, "frames": []})),
    );
    sockets
        .refreshed(
            &0,
            Noted {
                committed: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    let (_, read) = host.object_reads.take().remove(0);
    assert_eq!(read[2]["seed"]["text"], "streaming");
    assert_eq!(read[2]["seed"]["reply"], "r1");
    assert_eq!(read[2]["row_origins"], true);
    let node = &saved(&sockets)["node"];
    assert_eq!(
        (&node["liveStart"], &node["liveOffset"], &node["live"]),
        (&json!(1), &json!(9), &json!(1))
    );

    // A settled segment is left to its committed row.
    let settled =
        json!([{"kind": "text", "turn": TURN, "segment": 3, "settled": true, "text": "x"}]);
    sockets
        .keep_deltas(&format!("tree:{TREE}"), "l1", 2, &settled.to_string())
        .unwrap();
    sockets
        .refreshed(
            &0,
            Noted {
                committed: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(host.object_reads.take()[0].1[2]["seed"], Value::Null);
}

/// A line numbers its live batches on its own, so the one a session moved
/// to can start below what the client was last shown of the one before.
#[tokio::test(flavor = "current_thread")]
async fn a_client_sees_the_live_text_of_the_line_its_session_moved_to() {
    for streams_first in [false, true] {
        let sockets = sockets(
            json!({"generation": "1", "checked": "1", "node": {"tree_id": TREE,
            "agent_id": TREE, "attachment": 2, "seq": 5, "turn": null, "line": "l1",
            "live": (3 << 24) + 50}}),
        );
        let host = sockets.host();
        let stream = || {
            let text = json!([{"kind": "text", "turn": TURN, "segment": 0, "text": "streaming"}]);
            let tree = format!("tree:{TREE}");
            sockets
                .keep_deltas(&tree, "l2", (2 << 24) + 1, &text.to_string())
                .unwrap();
        };
        let refresh = |committed| {
            sockets.refreshed(
                &0,
                Noted {
                    committed,
                    live: !committed,
                    ..Noted::default()
                },
            )
        };
        if streams_first {
            stream();
            refresh(false).await.unwrap();
        }
        let moved = json!({"cursor": "4", "seq": 6, "line": "l2", "turn": TURN, "frames": []});
        host.answer("wire_attach", Some(moved));
        refresh(true).await.unwrap();
        if !streams_first {
            stream();
            refresh(false).await.unwrap();
        }
        let shown = host
            .object_reads
            .take()
            .into_iter()
            .any(|(_, read)| read[2]["seed"]["text"] == "streaming");
        assert!(shown, "streams first: {streams_first}");
    }
}

/// A client shown `revision` 1, "Hello ", of a reply that is now
/// "Hello wor", which resyncs. Answers the text the baseline carries.
async fn resynced(segment: Option<u64>, live_bytes: Option<u64>) -> (Rc<HomeSockets<Host>>, Value) {
    let sockets = sockets(
        json!({"generation": "1", "checked": "1", "node": {"tree_id": TREE,
        "agent_id": TREE, "attachment": 2, "seq": 5, "turn": TURN, "line": "l1",
        "live": 1, "liveBytes": 6, "liveStart": 1, "liveOffset": 6}}),
    );
    reply_text(&sockets, 1, segment, "Hello ");
    reply_text(&sockets, 2, segment, "wor");
    let host = sockets.host();
    host.answer("wire_attach", Some(baseline(6, live_bytes)));
    let resync = json!({"kind": "resync_transcript", "body": {"scope": "root"}});
    sockets
        .route(&0, &intent(1, &resync, &[]), false, false)
        .await
        .unwrap();
    let (_, read) = host.object_reads.take().remove(0);
    assert_eq!(read[2]["cursor"], Value::Null);
    sent(&sockets);
    (sockets, read[2]["seed"].clone())
}

fn reply_text(sockets: &HomeSockets<Host>, revision: u64, segment: Option<u64>, text: &str) {
    let chunk = json!([{"kind": "text", "turn": TURN, "segment": segment, "text": text}]);
    sockets
        .keep_deltas(&format!("tree:{TREE}"), "l1", revision, &chunk.to_string())
        .unwrap();
}

fn baseline(seq: u64, live_bytes: Option<u64>) -> Value {
    json!({"cursor": "4", "seq": seq, "line": "l1", "turn": TURN, "baseline": true,
        "live_bytes": live_bytes, "frames": []})
}

const LIVE: Noted = Noted {
    committed: false,
    live: true,
    queue: false,
    queue_unsure: false,
    activity: false,
    changed: None,
    released: false,
    sign_ins: Vec::new(),
};

#[tokio::test(flavor = "current_thread")]
async fn a_resync_in_a_reply_carries_the_reply_and_later_text_goes_on_from_it() {
    let (sockets, seed) = resynced(Some(0), Some(9)).await;
    assert_eq!(seed["text"], "Hello wor");
    // The refresh for text the baseline already carried sends nothing.
    sockets.refreshed(&0, LIVE).await.unwrap();
    assert_eq!(sent(&sockets), NOTHING);
    reply_text(&sockets, 3, Some(0), "ld");
    sockets.refreshed(&0, LIVE).await.unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["event"]]);
    let text = &frames[0][0]["observation"]["body"];
    assert_eq!(
        (&text["offset"], &text["end"], &text["text"]),
        (&json!(9), &json!(11), &json!("ld"))
    );
    assert_eq!(sockets.host().object_reads.take(), []);
}

#[tokio::test(flavor = "current_thread")]
async fn an_attach_in_a_reply_carries_the_reply_and_later_text_goes_on_from_it() {
    let sockets = sockets(json!({"generation": "1", "checked": "1"}));
    project_listed(&sockets);
    reply_text(&sockets, 1, Some(0), "Hello ");
    reply_text(&sockets, 2, Some(0), "wor");
    let host = sockets.host();
    let page = |seq, live_bytes, name: &str| {
        let mut view = baseline(seq, live_bytes);
        view["frames"] = json!([json!({"frame": name}).to_string()]);
        Some(view)
    };
    host.answers(
        "wire_attach",
        vec![page(1, None, "without"), page(2, Some(9), "with")],
    );
    let retained = json!({"host_generation": 1, "revision": 4, "token": "k"});
    let attach = json!({"op": "attach", "node": {"tree_id": TREE, "agent_id": TREE},
        "retained": retained});
    sockets
        .route(&0, &request(1, &attach), false, false)
        .await
        .unwrap();
    let reads = host.object_reads.take();
    assert_eq!(reads[0].1[2]["seed"], Value::Null);
    assert_eq!(reads[0].1[2]["retained"], retained);
    assert_eq!(reads[1].1[2]["seed"]["text"], "Hello wor");
    // Older text the client retained must not stand in for the page.
    assert_eq!(reads[1].1[2]["retained"], Value::Null);
    assert_eq!(sent(&sockets), [[json!({"frame": "with"})]]);
    // The refresh for text the page already carried sends nothing.
    sockets.refreshed(&0, LIVE).await.unwrap();
    assert_eq!(sent(&sockets), NOTHING);
    reply_text(&sockets, 3, Some(0), "ld");
    sockets.refreshed(&0, LIVE).await.unwrap();
    let frames = sent(&sockets);
    let text = &frames[0][0]["observation"]["body"];
    assert_eq!(
        (&text["offset"], &text["end"], &text["text"]),
        (&json!(9), &json!(11), &json!("ld"))
    );
}

/// A reply that starts streaming gets its live row though nothing was saved
/// since, and another agent's commits neither send it nor the page again.
#[tokio::test(flavor = "current_thread")]
async fn another_agents_commit_leaves_a_streaming_reply_as_it_is() {
    let sockets = attached(Some(TURN));
    let host = sockets.host();
    host.answer("queue", None);
    let rows = [(said_at(1), TranscriptRow::user("go"))];
    host.tree.replace(Some((4, BTreeMap::from(rows))));
    let committed = || Noted {
        committed: true,
        ..Noted::default()
    };
    sockets.refreshed(&0, committed()).await.unwrap();
    assert_eq!(tags(&sent(&sockets)), [["snapshot"]]);
    reply_text(&sockets, 1, Some(0), "Hello ");
    sockets.refreshed(&0, LIVE).await.unwrap();
    let frames = sent(&sockets).concat();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["frame"], "snapshot");
    assert_eq!(frames[0]["live_rows"][0]["len"], 6);

    sockets.refreshed(&0, committed()).await.unwrap();
    assert_eq!(sent(&sockets).concat(), [] as [Value; 0]);
    reply_text(&sockets, 2, Some(0), "world");
    sockets.refreshed(&0, LIVE).await.unwrap();
    let frames = sent(&sockets);
    let text = &frames[0][0]["observation"]["body"];
    assert_eq!(
        (&text["offset"], &text["text"]),
        (&json!(6), &json!("world"))
    );
}

/// Live batches can be lost on their way to Home or overtake each other. A
/// client is shown a reply from its start on or not at all, and all of it once
/// Home has all of it.
#[tokio::test(flavor = "current_thread")]
async fn a_reply_is_never_shown_without_its_start() {
    let reply = ["First", " 0", " 1", " 2"];
    // The batches in the order they arrive, and how many of them are shown.
    let orders: [(&[u64], usize); 7] = [
        (&[1, 2, 3, 4], 4),
        (&[2, 1, 3, 4], 4),
        (&[4, 3, 2, 1], 4),
        (&[1, 3, 4, 2], 4),
        (&[2, 3, 4], 0),
        (&[1, 3, 4], 1),
        (&[2, 1, 4], 2),
    ];
    for (arrive, count) in orders {
        let sockets = attached(Some(TURN));
        let host = sockets.host();
        host.answer("queue", None);
        let rows = [(said_at(1), TranscriptRow::user("go"))];
        host.tree.replace(Some((4, BTreeMap::from(rows))));
        let batch = |revision: u64, segment: u64, first: bool, text: &str| {
            let chunk = json!([{"kind": "text", "turn": TURN, "segment": segment, "after": 1,
                "first": first, "text": text}]);
            sockets
                .deltas_changed(&format!("tree:{TREE}"), "l1", revision, &chunk.to_string())
                .unwrap();
        };
        let mut shown = String::new();
        for revision in arrive {
            let text = reply[usize::try_from(*revision).unwrap() - 1];
            batch(*revision, 0, *revision == 1, text);
            settle(&sockets).await;
            read_live(&sockets, &mut shown);
            assert!(reply.concat().starts_with(&shown), "{arrive:?}: {shown:?}");
        }
        assert_eq!(shown, reply[..count].concat(), "{arrive:?}");
        // The next reply does not wait for what the one before it lost.
        batch(5, 1, true, "Second");
        batch(6, 1, false, " 0");
        settle(&sockets).await;
        read_live(&sockets, &mut shown);
        assert_eq!(shown, "Second 0", "{arrive:?}");
    }
}

/// Applies what the client was sent since to the live reply it shows.
fn read_live(sockets: &HomeSockets<Host>, shown: &mut String) {
    for frame in sent(sockets).concat() {
        if frame["frame"] == "snapshot" {
            let live = &frame["live_rows"][0]["row"];
            let mut items = frame["items"].as_array().unwrap().iter();
            let row = items.find(|item| item["key"] == *live);
            *shown = row
                .map_or("", |row| row["row"]["text"].as_str().unwrap())
                .to_owned();
        } else {
            let text = &frame["observation"]["body"];
            assert_eq!(text["offset"], shown.len());
            shown.push_str(text["text"].as_str().unwrap());
        }
    }
}

/// What Home hears at the end of a reply, from two actors.
#[derive(Clone, Copy, Debug)]
enum End {
    /// The line: the reply's text is complete.
    Settled,
    /// The Tree: the reply is committed.
    Saved,
}

/// The reply was streamed from feed position 2.
fn ended(sockets: &HomeSockets<Host>, end: End) {
    match end {
        End::Settled => {
            let last = json!([{"kind": "text", "turn": TURN, "segment": 1, "after": 2,
                "settled": true, "text": ""}]);
            let tree = format!("tree:{TREE}");
            sockets
                .deltas_changed(&tree, "l1", 2, &last.to_string())
                .unwrap();
        }
        End::Saved => {
            if let Some((revision, rows)) = &mut *sockets.host().tree.borrow_mut() {
                *revision += 1;
                rows.insert(said_at(3), TranscriptRow::assistant("Done."));
            }
            sockets.tree_changed(TREE).unwrap();
        }
    }
}

const fn said_at(anchor: u64) -> RowKey {
    RowKey::new(anchor, Lane::Runtime, 0)
}

/// Home can hear that a reply is saved before it hears that it ended, or
/// never hear the latter. Every page shows the reply once all the same, beside
/// the one before it, which has the same words.
#[tokio::test(flavor = "current_thread")]
async fn a_reply_is_shown_once_however_its_end_reaches_home() {
    use End::{Saved, Settled};
    let attach = json!({"op": "attach", "node": {"tree_id": TREE, "agent_id": TREE}});
    let resync = json!({"kind": "resync_transcript", "body": {"scope": "root"}});
    // A client that opens the session, one that resyncs, and one that only
    // looks on while another agent commits.
    for asks in [
        Some(request(1, &attach)),
        Some(intent(1, &resync, &[])),
        None,
    ] {
        // What arrives while the page with the live reply is read, and after.
        let orders: [(&[End], &[End]); 7] = [
            (&[Settled, Saved], &[]),
            (&[Saved, Settled], &[]),
            (&[Saved], &[Settled]),
            (&[Settled], &[Saved]),
            (&[Saved], &[]),
            (&[], &[Settled, Saved]),
            (&[], &[Saved, Settled]),
        ];
        for (during, after) in orders {
            let sockets = sockets(
                json!({"generation": "1", "checked": "1", "next": 3, "node": {"tree_id": TREE,
                "agent_id": TREE, "attachment": 2, "seq": 5, "turn": TURN, "line": "l1",
                "cursor": "4", "live": 1, "liveBytes": 5, "liveStart": 1, "liveOffset": 5}}),
            );
            project_listed(&sockets);
            let host = sockets.host();
            host.answer("queue", None);
            let rows = [(said_at(2), TranscriptRow::assistant("Done."))];
            host.tree.replace(Some((4, BTreeMap::from(rows))));
            let text = json!([{"kind": "text", "turn": TURN, "segment": 1, "after": 2,
                "text": "Done."}]);
            sockets
                .keep_deltas(&format!("tree:{TREE}"), "l1", 1, &text.to_string())
                .unwrap();

            let mut work: LocalFuture<'_, ()> = if let Some(asks) = &asks {
                Box::pin(sockets.message(&0, Some(asks.clone())))
            } else {
                host.tree.borrow_mut().as_mut().unwrap().0 += 1;
                sockets.tree_changed(TREE).unwrap();
                host.tasks.take().pop().unwrap()
            };
            let seeded = || {
                let reads = host.object_reads.borrow();
                reads.iter().any(|(_, read)| !read[2]["seed"].is_null())
            };
            while !seeded() {
                let polled = work.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                assert!(polled.is_pending());
            }
            for end in during {
                ended(&sockets, *end);
            }
            work.await;
            settle(&sockets).await;
            for end in after {
                ended(&sockets, *end);
                settle(&sockets).await;
            }

            let sent = sent(&sockets);
            let pages = sent.iter().flatten().filter(|f| f["frame"] == "snapshot");
            let shown: Vec<_> = pages
                .map(|page| {
                    let items = page["items"].as_array().unwrap().iter();
                    items.filter(|item| item["row"]["text"] == "Done.").count()
                })
                .collect();
            assert!(
                !shown.is_empty() && shown.iter().all(|shown| *shown == 2),
                "{asks:?}: {during:?}, then {after:?}: {shown:?}"
            );
        }
    }
}

/// A baseline that could not carry the reply leaves no live row, so the next
/// text starts one: with the whole reply, except from a line that predates
/// segments, whose earlier text a commit may have absorbed.
#[tokio::test(flavor = "current_thread")]
async fn text_after_a_baseline_without_the_reply_starts_a_whole_row() {
    for (segment, whole) in [(Some(0), "Hello world"), (None, "world")] {
        let (sockets, _) = resynced(segment, None).await;
        reply_text(&sockets, 3, segment, "ld");
        let host = sockets.host();
        host.answer("wire_attach", Some(baseline(7, Some(whole.len() as u64))));
        sockets.refreshed(&0, LIVE).await.unwrap();
        let (_, read) = host.object_reads.take().remove(0);
        assert_eq!(read[2]["seed"]["text"], whole);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_model_request_wait_is_shown_once_per_change_of_its_turn() {
    let sockets = sockets(
        json!({"generation": "1", "checked": "1", "node": {"tree_id": TREE,
        "agent_id": TREE, "attachment": 2, "seq": 5, "turn": TURN, "line": "l1"}}),
    );
    let wait = |revision, chunk: Value| {
        sockets
            .keep_deltas(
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
        .refreshed(
            &0,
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
        .refreshed(
            &0,
            Noted {
                live: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(wait(2, json!({"kind": "started", "turn": TURN})), "applied");
    sockets
        .refreshed(
            &0,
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
        sockets
            .queue_changed(&tree, "l1", &mark("2", 1), &view)
            .unwrap(),
        "applied"
    );
    // A stale mark is not kept; an unreadable one, or view, is refused.
    assert_eq!(
        sockets
            .queue_changed(&tree, "l1", &mark("1", 9), &view)
            .unwrap(),
        "unchanged"
    );
    assert_eq!(
        sockets
            .queue_changed(&tree, "l1", &mark("x", 9), &view)
            .unwrap(),
        "refused"
    );
    let unlisted = json!({"items": 1, "paused": false}).to_string();
    assert_eq!(
        sockets
            .queue_changed(&tree, "l1", &mark("3", 1), &unlisted)
            .unwrap(),
        "refused"
    );
    sockets
        .refreshed(
            &0,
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
        sockets
            .queue_changed(&tree, "l1", &mark("2", 2), &view)
            .unwrap(),
        "applied"
    );
    sockets
        .refreshed(
            &0,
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
        sockets
            .queue_changed(&tree, "l1", &mark("1", 1), &view)
            .unwrap(),
        "applied"
    );
}

/// The read of an edit's own socket can overtake the line's push of the same
/// queue, which is then stale. The other sockets must hear of it all the same.
#[tokio::test(flavor = "current_thread")]
async fn a_queue_read_before_its_push_reaches_every_socket_once() {
    let sockets = attached(None);
    let host = sockets.host();
    let tree = format!("tree:{TREE}");
    let mark = |seq: u64| json!({"generation": "1", "seq": seq});
    let old = queue_view(&[("a", 1, "one"), ("b", 1, "two")]);
    let mut first = old.clone();
    first["mark"] = mark(1);
    let old = old.to_string();
    host.answer("wire_attach", Some(committed_view(6, false)));
    host.answer("queue", Some(first));
    sockets
        .queue_changed(&tree, "l1", &mark(1).to_string(), &old)
        .unwrap();
    let other = peer(
        &sockets,
        "p",
        json!({"node": {"tree_id": TREE, "agent_id": TREE, "attachment": 3,
        "seq": 5, "turn": null, "line": "l1"}}),
    );
    settle(&sockets).await;
    sent(&sockets);
    peer_sent(&sockets, other);
    host.reads();

    // The line marks its push 2 and the read 3; the read arrives first.
    let new = queue_view(&[("b", 2, "two"), ("a", 1, "one")]);
    let mut read = new.clone();
    read["mark"] = mark(3);
    host.answer("queue", Some(read));
    host.edit_applies.set(Some(true));
    let edit = json!({"kind": "move_queued", "body": {"id": "b", "revision": 1, "new_index": 0}});
    sockets.message(&0, Some(intent(1, &edit, &[]))).await;
    settle(&sockets).await;
    let pushed = sockets
        .queue_changed(&tree, "l1", &mark(2).to_string(), &new.to_string())
        .unwrap();
    assert_eq!(pushed, "unchanged");
    settle(&sockets).await;

    assert_eq!(
        queues(peer_sent(&sockets, other)),
        ["b"],
        "the other device"
    );
    assert_eq!(queues(sent(&sockets)), ["b"], "the one that asked");
    assert_eq!(host.reads(), ["queue"]);

    // The queue changes and changes back while it is read again. The other
    // device heard of the first change, so it must hear of the second.
    host.queue_waits.set(true);
    let mut read = new;
    read["mark"] = mark(5);
    host.answer("queue", Some(read));
    let changes = async {
        while host.object_reads.borrow().is_empty() {
            host.sleep(0).await;
        }
        let pushed = sockets.queue_changed(&tree, "l1", &mark(4).to_string(), &old);
        assert_eq!(pushed.unwrap(), "applied");
        settle(&sockets).await;
        assert_eq!(queues(peer_sent(&sockets, other)), ["a"]);
        host.queue_waits.set(false);
    };
    let asks = async {
        sockets.message(&0, Some(intent(2, &edit, &[]))).await;
        settle(&sockets).await;
    };
    tokio::join!(asks, changes);
    settle(&sockets).await;
    assert_eq!(
        queues(peer_sent(&sockets, other)),
        ["b"],
        "the other device"
    );
}

/// Home keeps the queues of some lines only. A client whose queue changed and
/// was dropped before it was sent gets it from the line, also when an older
/// view comes late, and that one does not take a client back.
#[tokio::test(flavor = "current_thread")]
async fn a_queue_other_queues_pushed_out_still_reaches_its_client() {
    let tree = format!("tree:{TREE}");
    let mark = |seq: u64| json!({"generation": "1", "seq": seq});
    let a = queue_view(&[("a", 1, "one")]);
    let b = queue_view(&[("b", 1, "two")]);
    for (sent_first, late) in [(false, false), (false, true), (true, true)] {
        let sockets = attached(None);
        let host = sockets.host();
        let push = |tree: &str, line: &str, seq: u64, view: &Value| {
            let pushed =
                sockets.queue_changed(tree, line, &mark(seq).to_string(), &view.to_string());
            assert_eq!(pushed.unwrap(), "applied");
        };
        push(&tree, "l1", 1, &a);
        settle(&sockets).await;
        assert_eq!(queues(sent(&sockets)), ["a"]);
        push(&tree, "l1", 3, &b);
        if sent_first {
            settle(&sockets).await;
            assert_eq!(queues(sent(&sockets)), ["b"]);
        }
        for n in 0..64 {
            push(&format!("tree:other{n}"), &format!("other{n}"), 1, &a);
        }
        if late {
            // The line's view before that one arrives only now.
            push(&tree, "l1", 2, &a);
        }
        let mut read = b.clone();
        read["mark"] = mark(3);
        host.answer("wire_attach", Some(committed_view(6, false)));
        host.answer("queue", Some(read));
        settle(&sockets).await;
        sockets.retry().await.unwrap();
        settle(&sockets).await;
        let shown = queues(sent(&sockets));
        assert_eq!(shown.len(), usize::from(!sent_first), "{shown:?}");
        assert!(shown.iter().all(|id| id == "b"), "{shown:?}");
        assert!(saved(&sockets).get("retry").is_none());
    }
}

/// Home cannot tell that a view came late once it dropped the later one. A
/// client that connects again gets the queue from the line, and so do those
/// already there.
#[tokio::test(flavor = "current_thread")]
async fn a_client_that_reconnects_gets_the_queue_its_line_holds() {
    let sockets = sockets(json!({"generation": "1", "checked": "1", "node": null}));
    project_listed(&sockets);
    let host = sockets.host();
    host.tree.replace(Some((1, BTreeMap::new())));
    let mark = |seq: u64| json!({"generation": "2", "seq": seq});
    let push = |tree: &str, line: &str, seq: u64, id: &str| {
        let view = queue_view(&[(id, 1, id)]).to_string();
        let pushed = sockets.queue_changed(tree, line, &mark(seq).to_string(), &view);
        assert_eq!(pushed.unwrap(), "applied");
    };
    let tree = format!("tree:{TREE}");
    push(&tree, "l1", 99, "held");
    for n in 0..64 {
        push(&format!("tree:other{n}"), &format!("other{n}"), 1, "other");
    }
    push(&tree, "l1", 98, "stale");
    settle(&sockets).await;
    let other = peer(
        &sockets,
        "p",
        json!({"node": {"tree_id": TREE, "agent_id": TREE, "attachment": 3,
        "seq": 5, "turn": null, "line": "l1"}}),
    );
    let mut read = queue_view(&[("held", 1, "held")]);
    read["mark"] = mark(100);
    host.answer("queue", Some(read));
    let attach = json!({"op": "attach", "node": {"tree_id": TREE, "agent_id": TREE}});
    sockets.message(&0, Some(request(1, &attach))).await;
    settle(&sockets).await;
    assert_eq!(queues(sent(&sockets)), ["held"]);
    assert_eq!(queues(peer_sent(&sockets, other)), ["held"]);
}

/// The queue can change while an attach reads it, and other lines can push the
/// change out before the read answers. The client gets the change, never the
/// queue from before it.
#[tokio::test(flavor = "current_thread")]
async fn a_queue_that_changes_while_a_client_attaches_is_the_one_it_gets() {
    let sockets = sockets(json!({"generation": "1", "checked": "1", "node": null}));
    project_listed(&sockets);
    let host = sockets.host();
    host.tree.replace(Some((1, BTreeMap::new())));
    let mark = |seq: u64| json!({"generation": "2", "seq": seq});
    let push = |tree: &str, line: &str, seq: u64, id: &str| {
        let view = queue_view(&[(id, 1, id)]).to_string();
        sockets
            .queue_changed(tree, line, &mark(seq).to_string(), &view)
            .unwrap()
    };
    let push_out = |seq: u64| {
        for n in 0..64 {
            push(
                &format!("tree:other{n}"),
                &format!("other{n}"),
                seq,
                "other",
            );
        }
    };
    let tree = format!("tree:{TREE}");
    let mut read = queue_view(&[("earlier", 1, "earlier")]);
    read["mark"] = mark(10);
    host.answer("queue", Some(read));
    host.queue_waits.set(true);
    let attach = json!({"op": "attach", "node": {"tree_id": TREE, "agent_id": TREE}});
    let attaches = async {
        sockets.message(&0, Some(request(1, &attach))).await;
    };
    let changes = async {
        while !host
            .object_reads
            .borrow()
            .iter()
            .any(|read| read.0 == "queue")
        {
            host.sleep(0).await;
        }
        assert_eq!(push(&tree, "l1", 11, "current"), "applied");
        push_out(1);
        host.queue_waits.set(false);
    };
    tokio::join!(attaches, changes);
    settle(&sockets).await;
    assert_eq!(queues(sent(&sockets)), ["current"]);

    // Home keeps it for the read alone: later it goes as any other does.
    assert_eq!(push(&tree, "l1", 9, "late"), "unchanged");
    push_out(2);
    assert_eq!(push(&tree, "l1", 9, "late"), "applied");
}

/// The first message of each queue among `frames`.
fn queues(frames: Vec<Vec<Value>>) -> Vec<Value> {
    let shown = frames
        .into_iter()
        .flatten()
        .map(|mut frame| frame["observation"].take());
    shown
        .filter(|shown| shown["kind"] == "queue_snapshot")
        .map(|shown| shown["body"]["items"][0]["id"].clone())
        .collect()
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
    assert!(!sockets.refreshed(&0, Noted::default()).await.unwrap());
    assert_eq!(saved(&sockets)["retry"], NOW + 500);
    assert_eq!(host.armed.take(), [NOW + 500]);
    // Nothing is due before then, and the generation is still unchecked.
    host.answer(
        "wire_attach",
        Some(json!({"cursor": "3", "seq": 6, "line": "l1",
        "baseline": true, "frames": []})),
    );
    host.now.set(NOW + 500);
    // The committed read recovered but the queue RPC is still failing.
    assert!(!sockets.refreshed(&0, Noted::default()).await.unwrap());
    assert_eq!(saved(&sockets)["retry"], NOW + 1000);
    host.answer("queue", Some(queue_view(&[])));
    host.now.set(NOW + 1000);
    assert!(sockets.refreshed(&0, Noted::default()).await.unwrap());
    let state = saved(&sockets);
    assert!(state.get("retry").is_none(), "{state}");
    assert_eq!(state["checked"], sockets.home.generation().to_string());
    assert_eq!(state["node"]["cursor"], "3");
    assert!(!sockets.refreshed(&0, Noted::default()).await.unwrap());
}

fn limited_account() -> v14::RootAccountView {
    v14::RootAccountView {
        kind: "codex".to_owned(),
        account: "codex".to_owned(),
        moving_to: None,
        limit: Some(v14::RootLimit {
            turn_id: "t1".to_owned(),
            since: 5,
            resets_at: Some(9),
            alternatives: Vec::new(),
            continue_at: None,
        }),
    }
}

/// Rows and attachments refuse what a client does not know, so one that does
/// not name the capability sees what it saw before there was any.
#[tokio::test(flavor = "current_thread")]
async fn only_a_client_that_asked_sees_the_roots_account_and_its_wait() {
    let asked = json!({"frame": "hello", "proto": 14, "binary_id": "c", "caps": ["root_account"]});
    for (hello, asked) in [(hello(), false), (asked.to_string(), true)] {
        let sockets = sockets(json!({}));
        let publish = |revision, reason: &Value| {
            let row = DirectoryProjection {
                proto: 1,
                stream: Stream {
                    src: format!("tree:{TREE}"),
                    dst: "home".into(),
                },
                revision,
                body: Some(json!({
                    "session": "s1", "node": {"tree_id": TREE, "agent_id": TREE},
                    "title": null, "workspace": "/work", "profile": null, "status": "completed",
                    "runner": {"name": "r", "runner_id": "m", "workspace_root": "/work",
                        "workspace_cwd": "/work"}, "account": "codex",
                    "attention": [reason], "created_at": 1_000, "updated_at": 2_000,
                })),
            };
            sockets.run(|home| home.project_directory(&row)).unwrap();
        };
        let limit = json!({"reason": "usage_limit", "account": "codex", "since": 5});
        let mut waiting = limit.clone();
        waiting["continue_at"] = json!(9);
        let shown = if asked { &waiting } else { &limit };
        let account = asked.then(|| json!("codex"));
        publish(1, &waiting);

        sockets.route(&0, &hello, true, false).await.unwrap();
        assert_eq!(reply(&sockets)["frame"], "welcome");
        for op in [
            json!({"op": "list_sessions", "include_archived": true}),
            json!({"op": "session_lookup", "session": "s1"}),
        ] {
            sockets
                .route(&0, &request(1, &op), false, false)
                .await
                .unwrap();
            let rows = reply(&sockets)["outcome"]["ok"]["rows"].take();
            assert_eq!(rows[0]["attention"], json!([shown]), "{op}");
            assert_eq!(rows[0].get("account"), account.as_ref(), "{op}");
        }
        let watch = json!({"op": "watch_sessions", "include_archived": true});
        sockets
            .route(&0, &request(2, &watch), false, false)
            .await
            .unwrap();
        let frames = sent(&sockets);
        assert_eq!(frames[1][0]["rows"][0]["attention"], json!([shown]));
        assert_eq!(frames[1][0]["rows"][0].get("account"), account.as_ref());
        // The wait ends, and starts again.
        for (revision, reason, shown) in [(2, &limit, &limit), (3, &waiting, shown)] {
            publish(revision, reason);
            let noted = Noted {
                changed: Some(super::refresh::Changed::Tree(TREE.to_owned())),
                ..Noted::default()
            };
            sockets.refreshed(&0, noted).await.unwrap();
            let row = reply(&sockets)["rows"][0].take();
            assert_eq!(row["attention"], json!([shown]));
            assert_eq!(row.get("account"), account.as_ref());
        }

        *sockets.host().tree.borrow_mut() = Some((3, BTreeMap::new()));
        *sockets.host().accounts.borrow_mut() = Some(vec![
            ("codex", true),
            ("codex/work", true),
            ("codex/broken", false),
            ("claude/work", true),
        ]);
        let attach = json!({"op": "attach", "node": {"tree_id": TREE, "agent_id": TREE}});
        sockets
            .route(&0, &request(3, &attach), false, false)
            .await
            .unwrap();
        let frames: Vec<Value> = sent(&sockets).into_iter().flatten().collect();
        let account = frames
            .iter()
            .position(|frame| frame["observation"]["kind"] == "root_account");
        assert_eq!(account.is_some(), asked);
        if let Some(at) = account {
            assert_eq!(
                frames[at]["observation"]["body"]["limit"],
                json!({"turn_id": "t1", "since": 5, "resets_at": 9,
                    "alternatives": ["codex/work"]})
            );
            let busy = frames
                .iter()
                .position(|frame| frame["observation"]["kind"] == "set_busy");
            assert!(busy > Some(at), "{frames:?}");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_continue_reaches_the_tree_and_its_refusal_says_why() {
    let sockets = offers_account(&attached(None));
    let attachment = saved(&sockets)["node"]["attachment"].clone();
    let op = |op: &str| json!({"op": op, "attachment": attachment, "turn_id": "t1"});
    for (name, sent) in [
        ("continue_at_reset", "continue_at_reset"),
        ("cancel_continue", "cancel_continue"),
    ] {
        sockets
            .route(&0, &request(3, &op(name)), false, false)
            .await
            .unwrap();
        assert_eq!(
            reply(&sockets)["outcome"],
            json!({"ok": {"answer": "accepted", "duplicate": false}})
        );
        assert_eq!(
            sockets.host().tree_requests.take(),
            [(
                "root_account".to_owned(),
                json!([TREE, {"request": sent, "turn": "t1"}])
            )]
        );
    }
    *sockets.host().tree_receipt.borrow_mut() =
        json!({"kind": "account_refused", "reason": {"refusal": "no_reset_time"}});
    sockets
        .route(&0, &request(4, &op("continue_at_reset")), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused": {"refusal": "account_choice_refused",
            "reason": {"refusal": "no_reset_time"}}})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_move_reaches_the_tree_only_for_a_ready_account() {
    let to = |account: &str| {
        json!({"op": "move_root_account", "attachment": 2, "from": "codex", "to": account,
            "turn_id": "t1"})
    };
    let sockets = offers_account(&attached(None));
    for (account, listed, reason) in [
        (
            "codex/broken",
            true,
            json!({"refusal": "account_choice_invalid", "kind": "codex", "account": "codex/broken",
                "reason": "it is not ready"}),
        ),
        (
            "codex/gone",
            true,
            json!({"refusal": "account_choice_invalid", "kind": "codex", "account": "codex/gone",
                "reason": "the credential gateway does not have it"}),
        ),
        (
            "codex/work",
            false,
            json!({"refusal": "failed",
                "reason": "the credential gateway did not list its accounts"}),
        ),
        ("codex/work", true, Value::Null),
    ] {
        *sockets.host().accounts.borrow_mut() =
            listed.then(|| vec![("codex/work", true), ("codex/broken", false)]);
        sockets
            .route(&0, &request(3, &to(account)), false, false)
            .await
            .unwrap();
        let outcome = reply(&sockets)["outcome"].take();
        let requests = sockets.host().tree_requests.take();
        if reason.is_null() {
            assert_eq!(
                outcome,
                json!({"ok": {"answer": "accepted", "duplicate": false}})
            );
            let moves = json!({"request": "move", "from": "codex", "to": account, "turn": "t1"});
            assert_eq!(
                requests,
                [("root_account".to_owned(), json!([TREE, moves]))]
            );
        } else {
            assert_eq!(
                outcome,
                json!({"refused": {"refusal": "account_choice_refused", "reason": reason}})
            );
            assert!(requests.is_empty(), "{account}");
        }
    }

    let child = offers_account(&sockets_on_child());
    child
        .route(&0, &request(9, &to("codex/work")), false, false)
        .await
        .unwrap();
    assert!(reply(&child)["outcome"]["refused"].is_object());
    assert_eq!(child.host().tree_requests.take(), []);
}

/// An older client cannot read the refusals of these requests, so they are
/// no requests of this host for it, whatever they name.
#[tokio::test(flavor = "current_thread")]
async fn a_client_that_did_not_offer_the_root_account_cannot_ask_about_it() {
    let choice = json!({"kind": "extension", "body": {"choose_account": {
        "kind": "codex", "account": "claude/work", "continue_failed": true}}});
    let frames = |attachment: u64| {
        let op = |op: &str| json!({"op": op, "attachment": attachment, "turn_id": "t1"});
        let to = json!({"op": "move_root_account", "attachment": attachment, "from": "codex",
            "to": "codex/gone"});
        [op("continue_at_reset"), op("cancel_continue"), to].map(|op| request(3, &op))
    };
    // Nor does any client get an answer about the intent this replaces.
    let sockets = offers_account(&attached(None));
    sockets
        .route(&0, &intent(3, &choice, &[]), false, false)
        .await
        .unwrap();
    let unsupported = reply(&sockets)["outcome"].take();
    assert!(
        unsupported.to_string().contains("\"unsupported\""),
        "{unsupported}"
    );

    for attachment in [2, 9] {
        for frame in frames(attachment) {
            let sockets = attached(None);
            sockets.route(&0, &frame, false, false).await.unwrap();
            assert_eq!(reply(&sockets)["outcome"], unsupported, "{frame}");
            assert_eq!(sockets.host().tree_requests.take(), []);
        }
    }
}

/// An archived session runs nothing, so it must not go on by itself.
#[tokio::test(flavor = "current_thread")]
async fn archiving_a_session_withdraws_its_wait() {
    let sockets = sockets(json!({"generation": "1"}));
    project(&sockets);
    let cancel = json!([TREE, {"request": "cancel_continue", "turn": null}]);
    for (archived, sent) in [
        (true, vec![("root_account".to_owned(), cancel)]),
        (false, vec![]),
    ] {
        let op = json!({"op": "archive_session", "session": "s1", "archived": archived});
        sockets
            .route(&0, &request(5, &op), false, false)
            .await
            .unwrap();
        assert_eq!(
            reply(&sockets)["outcome"],
            json!({"ok": {"answer": "archive_updated", "session": "s1", "archived": archived}})
        );
        assert_eq!(sockets.host().tree_requests.take(), sent);
    }
}

/// The session's tree may not answer, and Home may stop right after.
#[tokio::test(flavor = "current_thread")]
async fn an_archive_and_the_end_of_its_wait_are_one_commit() {
    let sockets = sockets(json!({"generation": "1"}));
    sockets.host().fails.borrow_mut().push("root_account");
    project(&sockets);
    let pending = || {
        sockets
            .run(|home| home.protocol().pending(&format!("tree:{TREE}"), 8))
            .unwrap()
            .into_iter()
            .map(|envelope| envelope.body)
            .collect::<Vec<_>>()
    };
    let identity = IngressIdentity {
        principal: "ada".to_owned(),
        exp: NOW / 1000 + 600,
    };
    let ask = |id: &str, request: &RootAccountRequest| {
        sockets
            .run(|home| home.root_account(&identity, id, TREE, request, NOW))
            .unwrap()
    };
    let choose = RootAccountRequest::Move {
        from: "claude".to_owned(),
        to: "claude/next".to_owned(),
        turn: Some("turn-1".to_owned()),
    };
    let wait = RootAccountRequest::ContinueAtReset {
        turn: "turn-1".to_owned(),
    };
    assert_eq!(ask("r0", &wait), SessionStop::Pending);
    let op = json!({"op": "archive_session", "session": "s1", "archived": true});
    sockets
        .route(&0, &request(5, &op), false, false)
        .await
        .unwrap();
    let sent = pending();
    let cancel = json!({"kind": "root_account", "request": "cancel_continue", "turn": null});
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1], cancel, "after the wait it ends");
    assert!(!sockets.host().armed.borrow().is_empty());

    // An archived session takes no request to run a turn again, but answers
    // a repeat of one it took before as it did then.
    for (id, request) in [("r1", &choose), ("r2", &wait)] {
        assert!(matches!(
            ask(id, request),
            SessionStop::AccountRefused { .. }
        ));
    }
    assert_eq!(ask("r0", &wait), SessionStop::Pending);
    assert_eq!(pending(), sent);
    // Taking a wait back starts nothing.
    let withdraw = RootAccountRequest::CancelContinue {
        turn: Some("turn-1".to_owned()),
    };
    assert_eq!(ask("r4", &withdraw), SessionStop::Pending);
    let op = json!({"op": "archive_session", "session": "s1", "archived": false});
    sockets
        .route(&0, &request(6, &op), false, false)
        .await
        .unwrap();
    assert_eq!(ask("r3", &choose), SessionStop::Pending);
}

fn hello() -> String {
    json!({"frame": "hello", "proto": 14, "binary_id": "client", "caps": []}).to_string()
}

#[tokio::test(flavor = "current_thread")]
async fn tickets_go_to_admitted_identities_and_at_most_64_wait() {
    let sockets = sockets(json!({}));
    let identity = |principal: &str| json!({"principal": principal, "exp": NOW / 1000 + 600});
    let open = |identity: Value| sockets.open(&identity.to_string());
    assert_eq!(
        open(json!({"principal": 5, "exp": 1})).unwrap(),
        Opened::Refused
    );
    assert!(open(json!({"principal": "ada", "exp": 1, "extra": 0})).is_err());
    assert_eq!(open(identity("bob")).unwrap(), Opened::Refused);
    // The principal's JSON, quotes and escapes included, is at most 322
    // bytes.
    let longest = "\"".repeat(160);
    admit(&sockets, &["ada", &longest, &format!("{longest}x")]);
    sockets.settings_changed();
    assert!(matches!(
        open(identity(&longest)).unwrap(),
        Opened::Upgrade(_)
    ));
    assert_eq!(
        open(identity(&format!("{longest}x"))).unwrap(),
        Opened::Refused
    );

    for _ in 1..64 {
        assert!(matches!(open(identity("ada")).unwrap(), Opened::Upgrade(_)));
    }
    assert_eq!(open(identity("ada")).unwrap(), Opened::RetryLater);
    // A ticket lapses when its upgrade is due.
    sockets.host().now.set(NOW + 9_999);
    assert_eq!(open(identity("ada")).unwrap(), Opened::RetryLater);
    sockets.host().now.set(NOW + 10_000);
    assert!(matches!(open(identity("ada")).unwrap(), Opened::Upgrade(_)));
}

#[tokio::test(flavor = "current_thread")]
async fn an_upgrade_spends_its_ticket_and_saves_a_fresh_connection() {
    let sockets = sockets(json!({}));
    let exp = NOW / 1000 + 5;
    let ticket = || match sockets
        .open(&json!({"principal": "ada", "exp": exp}).to_string())
        .unwrap()
    {
        Opened::Upgrade(ticket) => ticket,
        other => panic!("{other:?}"),
    };
    let wire = |ticket: &str| format!("/wire/{ticket}");
    let spent = ticket();
    assert_eq!(
        sockets.upgrade(&wire(&spent), "GET", None).await.unwrap(),
        Upgrade::Forbidden
    );
    assert_eq!(
        sockets
            .upgrade(&wire(&spent), "GET", Some("websocket"))
            .await
            .unwrap(),
        Upgrade::Forbidden,
        "a refused upgrade spends its ticket"
    );
    let posted = ticket();
    assert_eq!(
        sockets
            .upgrade(&wire(&posted), "POST", Some("websocket"))
            .await
            .unwrap(),
        Upgrade::Forbidden
    );
    // A ticket lapses when its upgrade is due, though its assertion has not.
    sockets.host().now.set(NOW - 6_000);
    let lapsed = ticket();
    sockets.host().now.set(NOW + 4_000);
    assert_eq!(
        sockets
            .upgrade(&wire(&lapsed), "GET", Some("websocket"))
            .await
            .unwrap(),
        Upgrade::Forbidden
    );
    assert!(sockets.host().accepted.borrow().is_empty());
    assert!(sockets.host().armed.borrow().is_empty());

    sockets.host().now.set(NOW);
    let accepted = ticket();
    assert_eq!(
        sockets
            .upgrade(&wire(&accepted), "GET", Some("WebSocket"))
            .await
            .unwrap(),
        Upgrade::Accepted
    );
    // The assertion expires before the hello deadline, so its alarm runs first.
    assert_eq!(*sockets.host().armed.borrow(), [exp * 1000]);
    assert_eq!(
        *sockets.host().accepted.borrow(),
        [crate::hosted::sessions::digest_parts(&[
            "home-socket",
            "ada"
        ])]
    );
    let state: Value = serde_json::from_str(
        sockets.host().peers.borrow()[0]
            .attachment
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    let conn = state["conn"].as_str().unwrap();
    assert!(conn.starts_with("id-") && conn != accepted, "{state}");
    assert_eq!(
        state,
        json!({"conn": conn, "principal": "ada", "exp": exp, "helloBy": NOW + 10_000,
            "generation": null, "checked": sockets.home.generation().to_string(), "ids": [],
            "next": 1, "node": null, "watch": null, "rate": 60.0, "rateAt": NOW,
            "outputAt": NOW, "outputBytes": 0.0})
    );

    // At most 64 sockets are open.
    sockets
        .host()
        .peers
        .borrow_mut()
        .extend((0..62).map(|_| Peer::default()));
    let full = ticket();
    assert_eq!(
        sockets
            .upgrade(&wire(&full), "GET", Some("websocket"))
            .await
            .unwrap(),
        Upgrade::Unavailable
    );
    assert_eq!(sockets.host().accepted.borrow().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn messages_are_answered_once_each_and_the_oldest_id_hole_is_reserved() {
    let sockets = sockets(json!({}));
    sockets.message(&0, Some(hello())).await;
    assert_eq!(reply(&sockets)["frame"], "welcome");
    // Any u64 id is kept exactly.
    sockets.message(&0, Some(ping(u64::MAX))).await;
    assert_eq!(reply(&sockets), pong(u64::MAX));
    let max = u64::MAX.to_string();
    assert_eq!(saved(&sockets)["ids"], json!([[max, max]]));
    sockets.message(&0, Some(ping(u64::MAX))).await;
    assert_eq!(
        sent(&sockets),
        NOTHING,
        "an answered id is not answered again"
    );

    // Nine odd ids make ten ranges; the oldest two merge, reserving 2.
    for id in (1..=17).step_by(2) {
        sockets.message(&0, Some(ping(id))).await;
        assert_eq!(reply(&sockets), pong(id));
    }
    sockets.message(&0, Some(ping(2))).await;
    assert_eq!(sent(&sockets), NOTHING, "the reserved hole goes unanswered");
    sockets.message(&0, Some(ping(4))).await;
    assert_eq!(reply(&sockets), pong(4));
    let range = |start: u64, end: u64| json!([start.to_string(), end.to_string()]);
    assert_eq!(
        saved(&sockets)["ids"],
        json!([
            range(1, 5),
            range(7, 7),
            range(9, 9),
            range(11, 11),
            range(13, 13),
            range(15, 15),
            range(17, 17),
            [max, max]
        ])
    );
    assert_eq!(closed(&sockets), None);
}

#[tokio::test(flavor = "current_thread")]
async fn a_connection_sends_sixty_requests_at_once_and_one_more_per_fifty_ms() {
    let sockets = sockets(json!({"generation": "1", "helloBy": null}));
    for id in 1..=60 {
        sockets.message(&0, Some(ping(id))).await;
        assert_eq!(reply(&sockets), pong(id));
    }
    sockets.host().now.set(NOW + 50);
    sockets.message(&0, Some(ping(61))).await;
    assert_eq!(reply(&sockets), pong(61));
    sockets.host().now.set(NOW + 99);
    sockets.message(&0, Some(ping(62))).await;
    assert_eq!(sent(&sockets), NOTHING);
    assert_eq!(closed(&sockets), Some((1008, "message rate".to_owned())));
}

#[tokio::test(flavor = "current_thread")]
async fn intake_closes_what_it_cannot_queue_or_read() {
    let binary = sockets(json!({"generation": "1"}));
    binary.message(&0, None).await;
    assert_eq!(
        closed(&binary),
        Some((1003, "text messages only".to_owned()))
    );

    let expired = sockets(json!({"generation": "1", "exp": NOW / 1000}));
    expired.message(&0, Some(ping(1))).await;
    assert_eq!(closed(&expired), Some((1008, "access revoked".to_owned())));

    let garbled = sockets(json!({"generation": "1"}));
    garbled.message(&0, Some("{".to_owned())).await;
    assert_eq!(closed(&garbled), Some((1008, "bad wire frame".to_owned())));

    let long = sockets(json!({"generation": "1"}));
    long.message(&0, Some("x".repeat(16 * 1024 * 1024 + 1)))
        .await;
    assert_eq!(closed(&long), Some((1008, "input queue full".to_owned())));

    // Before hello, a request is read as a hello and refused.
    let early = sockets(json!({}));
    early.message(&0, Some(ping(1))).await;
    assert_eq!(
        reply(&early),
        json!({"frame": "refused", "kind": "malformed", "detail": "expected hello"})
    );
    assert_eq!(closed(&early), Some((1008, String::new())));

    let revoked = sockets(json!({"generation": "1"}));
    admit(&revoked, &["bob"]);
    revoked.message(&0, Some(ping(1))).await;
    assert_eq!(sent(&revoked), NOTHING);
    assert_eq!(closed(&revoked), Some((1008, "access revoked".to_owned())));
}

#[tokio::test(flavor = "current_thread")]
async fn the_sweep_closes_lapsed_sockets_and_the_alarm_runs_at_the_next_deadline() {
    let sockets = sockets(json!({}));
    let exp = NOW / 1000 + 600;
    let welcomed = peer(&sockets, "w", json!({"generation": "1", "helloBy": null}));
    assert_eq!(
        sockets.socket_alarm().unwrap(),
        Some(NOW + 10_000),
        "the hello deadline"
    );
    resave(&sockets, "helloBy", Value::Null);
    assert_eq!(
        sockets.socket_alarm().unwrap(),
        Some(exp * 1000),
        "the assertion expiry"
    );
    sockets.host().peers.borrow_mut()[welcomed - 1].attachment = Some(
        json!({"conn": "w", "principal": "ada", "exp": exp, "generation": "1", "next": 1,
            "node": null, "watch": null, "outputBytes": 0, "outputAt": NOW, "retry": NOW + 500,
            "ids": [], "rate": 60, "rateAt": NOW})
        .to_string(),
    );
    assert_eq!(
        sockets.socket_alarm().unwrap(),
        Some(NOW + 500),
        "a refresh retry"
    );

    resave(&sockets, "helloBy", json!(NOW + 10_000));
    let expiring = peer(
        &sockets,
        "e",
        json!({"exp": NOW / 1000 + 5, "generation": "1"}),
    );
    let unreadable = peer(&sockets, "u", json!({}));
    sockets.host().peers.borrow_mut()[unreadable - 1].attachment = Some("{}".to_owned());
    sockets.host().now.set(NOW + 9_999);
    sockets.sweep().unwrap();
    assert_eq!(closed(&sockets), None);
    let peers = |sockets: &HomeSockets<Host>| {
        sockets
            .host()
            .peers
            .borrow()
            .iter()
            .map(|peer| peer.closed.clone())
            .collect::<Vec<_>>()
    };
    let revoked = Some((1008, "access revoked".to_owned()));
    let failed = Some((1011, "wire delivery failed".to_owned()));
    assert_eq!(peers(&sockets), [None, revoked.clone(), failed.clone()]);
    sockets.host().now.set(NOW + 10_000);
    sockets.sweep().unwrap();
    assert_eq!(
        reply(&sockets),
        json!({"frame": "refused", "kind": "malformed", "detail": "expected hello"})
    );
    assert_eq!(closed(&sockets), Some((1008, String::new())));
    assert_eq!(peers(&sockets), [None, revoked, failed]);
    let _ = expiring;
}

#[tokio::test(flavor = "current_thread")]
async fn a_due_retry_refreshes_its_socket_and_a_later_one_waits() {
    let watch = json!({"attachment": 9, "seq": 0, "include_archived": false});
    let sockets = sockets(json!({"generation": "1", "helloBy": null, "watch": watch,
        "retry": NOW}));
    project(&sockets);
    let later = peer(&sockets, "l", json!({"retry": NOW + 1}));
    sockets.retry().await.unwrap();
    assert_eq!(tags(&sent(&sockets)), [["directory"]]);
    assert!(saved(&sockets).get("retry").is_none());
    assert_eq!(peer_sent(&sockets, later), NOTHING);
}

fn fork_intent(id: u64) -> String {
    intent(
        id,
        &json!({"kind": "fork_session", "body": {"compact": false}}),
        &[],
    )
}

#[tokio::test(flavor = "current_thread")]
async fn a_fork_whose_line_is_not_admitted_is_refused_as_an_operation() {
    let sockets = attached(None);
    sockets.host().answer("fork_source", Some(fork_source()));
    // A Line that is not admitted answers with its admission instead.
    sockets
        .host()
        .answer("export_history", Some(json!({"kind": "retry_later"})));
    sockets
        .route(&0, &fork_intent(1), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused": {"refusal": "session_unavailable",
            "detail": "hosted session operation refused"}})
    );
    assert_eq!(sockets.host().reads(), ["fork_source", "export_history"]);

    let child = sockets_on_child();
    child
        .route(&0, &fork_intent(2), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&child)["outcome"]["refused"]["detail"],
        "intent requires a root attachment"
    );
    assert_eq!(child.host().reads(), Vec::<String>::new());
}

fn delete_busy() -> Value {
    json!({"refused": {"refusal": "session_lifecycle_refused", "session": "s1",
        "reason": {"reason": "busy", "turn": true, "children": [], "children_truncated": false,
            "processes": [], "processes_truncated": false, "state_unknown": false}}})
}

fn delete_request(id: u64) -> String {
    request(id, &json!({"op": "delete_session", "session": "s1"}))
}

fn pending_delivery(sockets: &HomeSockets<Host>) {
    sockets
        .run(|home| {
            home.object.sql().run(
                "INSERT INTO object_protocol_outbox VALUES(?1,1,'m','{}')",
                &[crate::hosted::cloud::sql::Bind::Text(&format!(
                    "tree:{TREE}"
                ))],
            )?;
            Ok(())
        })
        .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn a_delete_with_a_delivery_to_its_tree_is_busy_and_forgets_nothing() {
    // A delivery already waiting keeps the tree open.
    let waiting = attached(None);
    project_listed(&waiting);
    pending_delivery(&waiting);
    waiting
        .route(&0, &delete_request(1), false, false)
        .await
        .unwrap();
    assert_eq!(reply(&waiting)["outcome"], delete_busy());
    assert_eq!(waiting.host().reads(), Vec::<String>::new());

    // A reset after reservation must keep admission fenced until recovery.
    let racing = attached(None);
    project_listed(&racing);
    racing
        .run(|home| {
            assert!(home.reserve_delete(TREE, NOW)?);
            assert!(!home.owns_tree(TREE)?);
            Ok(())
        })
        .unwrap();
    racing.host().answer("close_for_delete", Some(json!(true)));
    racing.retry().await.unwrap();
    assert_eq!(
        racing.host().reads(),
        ["close_for_delete", "forget", "release_import"]
    );
    // Neither cleanup RPC answered. Recovery must retry both without
    // attempting another close against the already tombstoned session.
    assert_eq!(racing.run(|home| home.lifecycle_work()).unwrap().len(), 1);
    assert_eq!(
        racing.socket_alarm().unwrap(),
        Some(NOW + 10_000),
        "hello comes first"
    );
    resave(&racing, "helloBy", Value::Null);
    racing.host().answer("release_import", None);
    for reply in [
        None,
        Some(json!({"kind":"retry_later"})),
        Some(json!({"kind":"refused"})),
    ] {
        racing.host().answer("forget", reply);
        racing.retry().await.unwrap();
        assert_eq!(racing.host().reads(), ["forget", "release_import"]);
        assert_eq!(racing.run(|home| home.lifecycle_work()).unwrap().len(), 1);
        assert_eq!(racing.socket_alarm().unwrap(), Some(NOW + 30_000));
    }
    racing
        .host()
        .answer("forget", Some(json!({"kind":"forgetting"})));
    racing.retry().await.unwrap();
    assert_eq!(racing.host().reads(), ["forget", "release_import"]);
    assert_eq!(racing.run(|home| home.lifecycle_work()).unwrap(), []);
    assert!(
        racing
            .run(|home| home.find_session("s1"))
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_delete_keeps_waiting_while_its_line_delivers() {
    let sockets = attached(None);
    project_listed(&sockets);
    let host = sockets.host();
    // Nothing was withdrawn, but the line is idle once it delivers.
    host.edit_applies.set(None);
    host.answers(
        "close_for_delete",
        vec![Some(json!(false)), Some(json!(false)), Some(json!(true))],
    );
    host.answer("root_line", Some(json!("line:l1")));
    host.answer("deliver_now", Some(json!(true)));
    sockets
        .route(&0, &delete_request(1), false, false)
        .await
        .unwrap();
    assert_eq!(
        sent(&sockets)[1][0]["outcome"],
        json!({"ok": {"answer": "deleted", "session": "s1"}})
    );
    assert_eq!(host.now.get(), NOW + 100);
}

#[tokio::test(flavor = "current_thread")]
async fn a_delete_without_a_root_line_or_an_attachment_on_the_session() {
    // A tree that will not close and names no root line stays busy.
    let lineless = attached(None);
    project_listed(&lineless);
    lineless
        .host()
        .answer("close_for_delete", Some(json!(false)));
    lineless.host().answer("root_line", None);
    lineless
        .route(&0, &delete_request(1), false, false)
        .await
        .unwrap();
    assert_eq!(reply(&lineless)["outcome"], delete_busy());
    assert_eq!(lineless.host().reads(), ["close_for_delete", "root_line"]);
    assert!(lineless.host().edits.borrow().is_empty());

    // A socket attached elsewhere deletes the session without a detach.
    let elsewhere = sockets(
        json!({"generation": "1", "node": {"tree_id": "other", "agent_id": "other",
        "attachment": 3, "seq": 0, "turn": null}}),
    );
    project_listed(&elsewhere);
    elsewhere
        .host()
        .answer("close_for_delete", Some(json!(true)));
    elsewhere
        .route(&0, &delete_request(2), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&elsewhere)["outcome"],
        json!({"ok": {"answer": "deleted", "session": "s1"}})
    );
    assert_eq!(saved(&elsewhere)["node"]["tree_id"], "other");
}

#[tokio::test(flavor = "current_thread")]
async fn a_revoked_connection_cannot_stop_or_release_a_listed_session() {
    for op in ["stop_session", "release_session"] {
        let sockets = attached(None);
        project_listed(&sockets);
        let other = peer(&sockets, "p", json!({}));
        admit(&sockets, &["bob"]);
        sockets
            .route(
                &0,
                &request(3, &json!({"op": op, "session": "s1"})),
                false,
                false,
            )
            .await
            .unwrap();
        settle(&sockets).await;
        assert_eq!(sent(&sockets), NOTHING, "{op}");
        assert_eq!(closed(&sockets), Some((1008, "access revoked".to_owned())));
        assert!(sockets.host().tree_requests.borrow().is_empty(), "{op}");
        assert!(sockets.host().process_stops.borrow().is_empty(), "{op}");
        assert_eq!(peer_sent(&sockets, other), NOTHING, "{op}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn an_idle_session_is_released_and_its_attachment_detached() {
    let sockets = attached(None);
    project_listed(&sockets);
    sockets
        .route(
            &0,
            &request(5, &json!({"op": "release_session", "session": "s1"})),
            false,
            false,
        )
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["detached"], ["response"]]);
    assert_eq!(frames[1][0]["outcome"], json!({"ok":{"answer":"released"}}));
}

#[tokio::test(flavor = "current_thread")]
async fn an_idle_interrupt_resets_nothing_unless_its_withdraw_applied() {
    let interrupt = json!({"kind": "interrupt"});
    let refused = attached(None);
    refused.host().edit_applies.set(Some(false));
    refused
        .route(&0, &intent(6, &interrupt, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&refused)["outcome"],
        json!({"ok":{"answer":"accepted","duplicate":false}})
    );
    assert_eq!(saved(&refused)["node"]["seq"], 5);

    let lineless = sockets(
        json!({"generation": "1", "node": {"tree_id": TREE, "agent_id": TREE,
        "attachment": 2, "seq": 5, "turn": null}}),
    );
    lineless
        .route(&0, &intent(6, &interrupt, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&lineless)["outcome"],
        json!({"ok":{"answer":"accepted","duplicate":false}})
    );
    assert!(lineless.host().edits.borrow().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_node_interrupt_aimed_at_the_root_interrupts_its_turn() {
    let sockets = attached(Some(TURN));
    *sockets.host().tree_receipt.borrow_mut() = json!({"kind": "reserved"});
    let interrupt = json!({"kind": "interrupt_topology_node", "body": {"agent_id": TREE}});
    sockets
        .route(&0, &intent(8, &interrupt, &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"ok":{"answer":"accepted","duplicate":false}})
    );
    let (kind, request) = sockets.host().tree_requests.take().pop().unwrap();
    assert_eq!(
        (kind.as_str(), &request["turn"]),
        ("stop_session", &json!(TURN))
    );
    assert!(sockets.host().process_stops.borrow().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_stop_answers_its_receipt_unless_the_tree_accepted_it() {
    let stop = request(9, &json!({"op": "stop_session", "session": "s1"}));
    for (receipt, outcome) in [
        (
            json!({"kind": "reserved"}),
            json!({"ok":{"answer":"accepted","duplicate":false}}),
        ),
        (
            json!({"kind": "rejected", "code": "grant_denied", "message": "no"}),
            json!({"refused":{"refusal":"out_of_reach"}}),
        ),
    ] {
        let sockets = attached(Some(TURN));
        project_listed(&sockets);
        running(&sockets, &[Some(TURN)]);
        *sockets.host().tree_receipt.borrow_mut() = receipt;
        sockets.route(&0, &stop, false, false).await.unwrap();
        assert_eq!(reply(&sockets)["outcome"], outcome);
        // The processes stop either way, and nothing waits for the turn.
        assert_eq!(sockets.host().process_stops.take().len(), 1);
        assert_eq!(sockets.host().now.get(), NOW);
    }

    // A turn that cannot be read while waiting proves nothing.
    let sockets = attached(Some(TURN));
    project_listed(&sockets);
    running(&sockets, &[Some(TURN), Some(UNREADABLE), None]);
    sockets.route(&0, &stop, false, false).await.unwrap();
    assert_eq!(
        reply(&sockets)["outcome"],
        json!({"refused":{"refusal":"session_unavailable",
            "detail":"outcome unknown; read state before retrying"}})
    );
    assert_eq!(sockets.host().now.get(), NOW);
}

#[tokio::test(flavor = "current_thread")]
async fn call_detail_bounds_the_agent_and_sends_the_target_when_the_line_fails() {
    let sockets = attached(None);
    project_listed(&sockets);
    let detail = |agent: &str| {
        json!({"kind": "request_call_detail", "body": {"call_id": "c", "session_id": "s1",
            "agent_id": agent}})
    };
    sockets
        .route(&0, &intent(7, &detail(&"a".repeat(129)), &[]), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"]["refusal"],
        "malformed"
    );
    assert_eq!(sockets.host().reads(), Vec::<String>::new());

    let target = json!({"kind": "line", "line": "line:l2", "preview": null});
    sockets.host().answer("call_target", Some(target.clone()));
    sockets
        .route(&0, &intent(8, &detail("c1"), &[]), false, false)
        .await
        .unwrap();
    let frames = sent(&sockets);
    assert_eq!(tags(&frames), [["response"], ["event"]]);
    assert_eq!(sockets.host().reads(), ["call_target", "call_detail"]);
    assert_eq!(
        frames[1][0]["observation"]["body"],
        json!({"session_id": "s1", "call_id": "c", "agent_id": "c1", "outcome": {"unavailable":
            {"reason": "call detail unavailable: the agent's line did not answer"}}})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_failing_platform_call_fails_the_request_after_any_answer() {
    // Peers cannot be listed: the release is refused after its detach.
    let release = attached(None);
    project_listed(&release);
    running(&release, &[None]);
    release.host().fails.borrow_mut().push("sockets");
    release
        .route(
            &0,
            &request(5, &json!({"op": "release_session", "session": "s1"})),
            false,
            false,
        )
        .await
        .unwrap();
    let frames = sent(&release);
    assert_eq!(tags(&frames), [["detached"], ["response"]]);
    assert_eq!(
        frames[1][0]["outcome"]["refused"]["detail"],
        "hosted session operation refused"
    );
    assert!(saved(&release)["node"].is_null());

    // Nor for a rename's directory change, which is already committed.
    let rename = sockets(json!({"generation": "1"}));
    project(&rename);
    rename.host().fails.borrow_mut().push("sockets");
    let op = json!({"op": "rename_session", "session": "s1", "title": "named"});
    rename
        .route(&0, &request(3, &op), false, false)
        .await
        .unwrap();
    assert_eq!(reply(&rename)["outcome"]["ok"]["answer"], "renamed");
    assert_eq!(rename.run(|home| home.lifecycle_work()).unwrap().len(), 1);
    rename.host().fails.borrow_mut().clear();
    rename.retry().await.unwrap();
    assert_eq!(rename.run(|home| home.lifecycle_work()).unwrap(), []);

    // A bye whose close fails fails the message.
    let bye = sockets(json!({"generation": "1"}));
    bye.host().fails.borrow_mut().push("close");
    let line = json!({"frame": "bye"}).to_string();
    assert!(bye.route(&0, &line, false, false).await.is_err());
    assert_eq!(tags(&sent(&bye)), [["bye"]]);

    // A buffer that cannot be read sends nothing, its refusal neither.
    let unbuffered = sockets(json!({"generation": "1"}));
    unbuffered.host().fails.borrow_mut().push("buffered");
    assert!(unbuffered.route(&0, &ping(4), false, false).await.is_err());
    assert_eq!(sent(&unbuffered), NOTHING);
}

#[tokio::test(flavor = "current_thread")]
async fn operation_ids_match_the_old_binding_for_any_request_id() {
    let sockets = sockets(
        json!({"generation": "1", "conn": "00000000-0000-4000-8000-0000000000c1",
        "node": {"tree_id": TREE, "agent_id": TREE, "attachment": 2, "seq": 5, "turn": null}}),
    );
    sockets
        .route(
            &0,
            &intent(u64::MAX, &json!({"kind": "stop_all_topology"}), &[]),
            false,
            false,
        )
        .await
        .unwrap();
    let (_, request) = sockets.host().tree_requests.take().pop().unwrap();
    assert_eq!(
        request["request_id"],
        "2538b3ea-d8ed-55f8-7025-8313e48ee5cc"
    );
}

/// The view a commit's refresh reads: a `baseline`, or a patch, from `seq`.
fn committed_view(seq: u64, baseline: bool) -> Value {
    json!({"cursor": "4", "seq": seq, "line": "l1", "baseline": baseline, "frames": []})
}

/// The Tree reads made since the last call, by operation and tree.
fn tree_reads(host: &Host) -> Vec<(String, Value)> {
    host.object_reads
        .take()
        .into_iter()
        .map(|(operation, arguments)| (operation, arguments[0].clone()))
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn facts_delivered_together_are_read_once_by_the_first_refresh() {
    let sockets = attached(None);
    let host = sockets.host();
    host.answer("wire_attach", Some(committed_view(6, false)));
    sockets.tree_changed(TREE).unwrap();
    let mut drain = host.tasks.take().pop().unwrap();
    // The drain yields before it reads the Tree, so the next fact lands
    // first and that read already holds it.
    let pending = drain
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending();
    assert!(pending && host.object_reads.borrow().is_empty());
    sockets.tree_changed(TREE).unwrap();
    assert!(host.tasks.borrow().is_empty(), "one drain serves both");
    drain.await;
    assert_eq!(tree_reads(host)[0], ("wire_attach".to_owned(), json!(TREE)));
}

/// A commit wakes the clients of its tree and those that watch the directory.
/// One attached to another tree reads nothing for it, however many come
/// before the first is sent.
#[tokio::test(flavor = "current_thread")]
async fn commits_to_one_tree_cost_the_clients_of_others_nothing() {
    let sockets = attached(None);
    let host = sockets.host();
    let other = "00000000-0000-4000-8000-000000000021";
    let elsewhere = json!({"tree_id": other, "agent_id": other, "attachment": 2, "seq": 5,
        "turn": null, "line": "l9"});
    for n in 0..8 {
        peer(&sockets, &format!("p{n}"), json!({"node": elsewhere}));
    }
    let watch = json!({"attachment": 4, "seq": 1, "include_archived": false});
    let watcher = peer(&sockets, "w", json!({"node": null, "watch": watch}));
    host.answer("wire_attach", Some(committed_view(6, false)));
    for _ in 0..3 {
        sockets.tree_changed(TREE).unwrap();
    }
    settle(&sockets).await;
    let read = tree_reads(host);
    assert!(read.iter().all(|(_, tree)| tree == TREE), "{read:?}");
    assert_eq!(peer_sent(&sockets, watcher).concat().len(), 1);
}

/// A session that changes while its attach is answered is read again: the
/// connection does not name it yet, and still hears of it.
#[tokio::test(flavor = "current_thread")]
async fn a_commit_during_an_attach_reaches_its_client() {
    let sockets = sockets(json!({"generation": "1", "checked": "1", "node": null}));
    project_listed(&sockets);
    let host = sockets.host();
    let said = |rows: &[&str]| {
        let rows = (1..).zip(rows);
        rows.map(|(at, text)| (said_at(at), TranscriptRow::assistant(*text)))
            .collect::<BTreeMap<_, _>>()
    };
    host.tree.replace(Some((1, said(&["before"]))));
    host.answer("queue", None);
    host.queue_waits.set(true);
    let attach = json!({"op": "attach", "node": {"tree_id": TREE, "agent_id": TREE}});
    let mut work = Box::pin(sockets.message(&0, Some(request(1, &attach))));
    let mut until = |asked: &str| {
        while !host
            .object_reads
            .borrow()
            .iter()
            .any(|(read, _)| read == asked)
        {
            let polled = work.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            assert!(polled.is_pending());
        }
    };
    // The session changes behind the page the attach is answered with.
    until("wire_attach");
    sockets.tree_changed(TREE).unwrap();
    until("queue");
    host.tree.replace(Some((2, said(&["before", "during"]))));
    host.queue_waits.set(false);
    work.await;
    settle(&sockets).await;
    let sent = serde_json::to_string(&sent(&sockets)).unwrap();
    assert!(sent.contains("during"), "{sent}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_slow_failed_refresh_is_retried_from_when_it_failed() {
    let sockets = attached(None);
    let host = sockets.host();
    // No view answers: the read fails after 900 ms.
    host.read_ms.set(900);
    let noted = Noted {
        committed: true,
        ..Noted::default()
    };
    assert!(!sockets.refreshed(&0, noted).await.unwrap());
    assert_eq!(saved(&sockets)["retry"], NOW + 900 + 500);
    assert_eq!(host.armed.take(), [NOW + 900 + 500]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_baseline_without_a_held_queue_has_the_alarm_read_it() {
    let sockets = attached(None);
    let host = sockets.host();
    host.answer("wire_attach", Some(committed_view(6, true)));
    let noted = Noted {
        committed: true,
        ..Noted::default()
    };
    assert!(sockets.refreshed(&0, noted).await.unwrap());
    // A refresh a Tree's fact started does not read the line.
    assert_eq!(saved(&sockets)["retry"], NOW);
    assert_eq!(host.armed.take(), [NOW]);
    assert_eq!(tree_reads(host), [("wire_attach".to_owned(), json!(TREE))]);
    // The due retry reads it and sends it.
    let mut view = queue_view(&[("q", 1, "later")]);
    view["mark"] = json!({"generation": "1", "seq": 1});
    host.answer("queue", Some(view));
    sockets.refreshed(&0, Noted::default()).await.unwrap();
    assert!(saved(&sockets).get("retry").is_none());
    let frames = sent(&sockets);
    let last = &frames.last().unwrap()[0];
    assert_eq!(last["observation"]["kind"], "queue_snapshot");
}

#[tokio::test(flavor = "current_thread")]
async fn a_baseline_resends_the_held_queue_and_a_patch_does_not() {
    let sockets = attached(None);
    let host = sockets.host();
    let mark = json!({"generation": "1", "seq": 1}).to_string();
    let view = queue_view(&[("q", 1, "later")]).to_string();
    let tree = format!("tree:{TREE}");
    sockets.queue_changed(&tree, "l1", &mark, &view).unwrap();
    let queue = Noted {
        queue: true,
        ..Noted::default()
    };
    sockets.refreshed(&0, queue).await.unwrap();
    assert_eq!(tags(&sent(&sockets)), [["event"]]);
    let committed = || Noted {
        committed: true,
        ..Noted::default()
    };
    host.answer("wire_attach", Some(committed_view(6, false)));
    sockets.refreshed(&0, committed()).await.unwrap();
    assert!(tags(&sent(&sockets)).iter().all(Vec::is_empty));
    // A baseline replaces the client's queue too.
    host.answer("wire_attach", Some(committed_view(7, true)));
    sockets.refreshed(&0, committed()).await.unwrap();
    let frames = sent(&sockets);
    let last = &frames.last().unwrap()[0];
    assert_eq!(last["observation"]["kind"], "queue_snapshot");
    assert_eq!(last["seq"], 8);
}

#[tokio::test(flavor = "current_thread")]
async fn a_commit_refreshes_only_the_sockets_attached_to_its_tree() {
    let sockets = attached(None);
    let host = sockets.host();
    let other = "00000000-0000-4000-8000-000000000021";
    let elsewhere = peer(
        &sockets,
        "p",
        json!({"node": {"tree_id": other, "agent_id": other, "attachment": 2,
        "seq": 5, "turn": null, "line": "l2"}}),
    );
    host.answer("wire_attach", Some(committed_view(6, false)));
    sockets.tree_changed(TREE).unwrap();
    settle(&sockets).await;
    assert_eq!(tree_reads(host), [("wire_attach".to_owned(), json!(TREE))]);
    assert_eq!(peer_sent(&sockets, elsewhere), NOTHING);
}

#[tokio::test(flavor = "current_thread")]
async fn a_message_queued_while_a_refresh_fails_is_still_answered() {
    let sockets = attached(None);
    let host = sockets.host();
    resave(&sockets, "helloBy", Value::Null);
    sockets.tree_changed(TREE).unwrap();
    let mut drain = host.tasks.take().pop().unwrap();
    let pending = drain
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending();
    assert!(pending);
    sockets.message(&0, Some(ping(1))).await;
    // No view answers, so the refresh fails; the drain answers the ping.
    drain.await;
    assert_eq!(saved(&sockets)["retry"], NOW + 500);
    assert_eq!(sent(&sockets), [[pong(1)]]);
}

#[tokio::test(flavor = "current_thread")]
async fn an_extended_queue_budgets_escaped_text_and_reads_by_revision() {
    let sockets = attached(None);
    sockets
        .route(
            &0,
            &request(1, &json!({"op":"enable_extensions"})),
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(reply(&sockets)["outcome"]["ok"]["answer"], "accepted");
    let text = "\n☕".repeat(9000);
    let mut view = queue_view(&[("q", 3, text.as_str()); 34]);
    for i in 0..34 {
        view["items"][i]["id"] = json!(format!("q{i}"));
    }
    view["paused"] = json!(true);
    sockets
        .queue_changed(
            &format!("tree:{TREE}"),
            "l1",
            r#"{"generation":"1","seq":1}"#,
            &view.to_string(),
        )
        .unwrap();
    sockets
        .refreshed(
            &0,
            Noted {
                queue: true,
                ..Noted::default()
            },
        )
        .await
        .unwrap();
    let frame = &sent(&sockets)[0][0];
    assert!(frame.to_string().len() < 1_048_576);
    let body = &frame["observation"]["body"];
    assert_eq!(body["items"][33]["id"], "q33");
    assert_eq!(body["items"][33]["truncated"], true);
    assert_eq!(body["drain"], "restored_paused");
    sockets.host().answer("queue", Some(view));
    for revision in [2, 3] {
        let op = json!({"op":"queue_item_read","attachment":2,"id":"q33","revision":revision,"offset":32768});
        sockets
            .route(&0, &request(revision, &op), false, false)
            .await
            .unwrap();
        let outcome = &reply(&sockets)["outcome"];
        if revision == 2 {
            assert_eq!(outcome["refused"]["refusal"], "queue_item_changed");
        } else {
            assert_eq!(outcome["ok"]["text"], text[32768..]);
            assert_eq!(outcome["ok"]["last"], true);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_queue_larger_than_an_attachment_is_saved_as_its_digest() {
    let sockets = attached(None);
    let tree = format!("tree:{TREE}");
    let follow_up = "x".repeat(2_000);
    let ids: Vec<String> = (0..16).map(|i| format!("q{i}")).collect();
    let items: Vec<_> = ids
        .iter()
        .map(|id| (id.as_str(), 1, follow_up.as_str()))
        .collect();
    let view = queue_view(&items).to_string();
    let mark = |seq: u64| json!({"generation": "1", "seq": seq}).to_string();
    let queue = || Noted {
        queue: true,
        ..Noted::default()
    };
    sockets.queue_changed(&tree, "l1", &mark(1), &view).unwrap();
    sockets.refreshed(&0, queue()).await.unwrap();
    let frames = sent(&sockets);
    assert_eq!(frames[0][0]["observation"]["kind"], "queue_snapshot");
    // The client got the whole view; the socket keeps far less than it.
    let attachment = sockets.host().attachment.borrow().clone().unwrap();
    assert!(
        view.len() > 32_000 && attachment.len() < 2_048,
        "{}",
        attachment.len()
    );
    // The same view at a later mark is not sent again.
    sockets.queue_changed(&tree, "l1", &mark(2), &view).unwrap();
    sockets.refreshed(&0, queue()).await.unwrap();
    assert_eq!(sent(&sockets), NOTHING);
}

#[tokio::test(flavor = "current_thread")]
async fn two_connections_show_the_same_child_each_from_its_own_place() {
    let sockets = attached(None);
    let host = sockets.host();
    let phone = peer(&sockets, "phone", json!({}));
    let open = json!({"kind": "open_agent_transcript", "body": {"agent_id": "c1"}});
    let view = |seq: u64, mark: &str, frame: &str| {
        Some(json!({"seq": seq, "mark": mark, "frames": [json!({"frame": frame}).to_string()]}))
    };
    for (socket, mark) in [(0, "m1"), (phone, "m2")] {
        host.answer("wire_agent", view(6, mark, "snapshot"));
        sockets
            .route(&socket, &intent(1, &open, &[]), false, false)
            .await
            .unwrap();
    }
    assert_eq!(tags(&sent(&sockets)), [["response"], ["snapshot"]]);
    assert_eq!(
        tags(&peer_sent(&sockets, phone)),
        [["response"], ["snapshot"]]
    );
    host.object_reads.take();

    // A commit is read for each from where that connection stands.
    let committed = || Noted {
        committed: true,
        ..Noted::default()
    };
    let marks = || -> Vec<Value> {
        let reads = host.object_reads.take();
        let agents = reads.iter().filter(|(name, _)| name == "wire_agent");
        agents.map(|(_, read)| read[2]["mark"].clone()).collect()
    };
    let root = || Some(json!({"seq": 6, "line": "l1", "turn": null, "frames": []}));
    host.answer("wire_attach", root());
    host.answer("wire_agent", view(7, "m3", "event"));
    sockets.refreshed(&0, committed()).await.unwrap();
    assert_eq!(marks(), ["m1"]);
    host.answer("wire_agent", view(7, "m4", "event"));
    sockets.refreshed(&phone, committed()).await.unwrap();
    assert_eq!(marks(), ["m2"]);
    let shown = |sent: Vec<Vec<Value>>| sent.concat().iter().any(|frame| frame["frame"] == "event");
    assert!(shown(sent(&sockets)) && shown(peer_sent(&sockets, phone)));

    // One closing its view leaves the other's open.
    let close = json!({"kind": "close_agent_transcript"});
    sockets
        .route(&0, &intent(2, &close, &[]), false, false)
        .await
        .unwrap();
    sockets.refreshed(&phone, committed()).await.unwrap();
    assert_eq!(marks(), ["m4"]);
    sockets.refreshed(&0, committed()).await.unwrap();
    assert_eq!(marks(), Vec::<Value>::new());
}

#[tokio::test(flavor = "current_thread")]
async fn an_open_agent_id_past_128_utf16_units_is_refused_before_it_is_saved() {
    let sockets = attached(None);
    let open = |id, agent: &str| {
        let open = json!({"kind": "open_agent_transcript", "body": {"agent_id": agent}});
        intent(id, &open, &[])
    };
    // A ping saves the connection as a request does; the refusal saves no
    // more than that.
    sockets.route(&0, &ping(6), false, false).await.unwrap();
    assert_eq!(reply(&sockets), pong(6));
    let node = saved(&sockets)["node"].clone();
    // Each emoji is two UTF-16 units and four bytes.
    sockets
        .route(&0, &open(7, &"😀".repeat(65)), false, false)
        .await
        .unwrap();
    assert_eq!(
        reply(&sockets)["outcome"]["refused"]["refusal"],
        "malformed"
    );
    assert_eq!(saved(&sockets)["node"], node);
    assert_eq!(sockets.host().reads(), Vec::<String>::new());
    assert_eq!(closed(&sockets), None);
    // 128 units is within the bound: the Tree is asked for the agent.
    sockets
        .route(&0, &open(8, &"😀".repeat(64)), false, false)
        .await
        .unwrap();
    assert_eq!(sockets.host().reads(), ["wire_agent"]);
}

/// Projects reach the sockets that asked for them in their `hello`, and no
/// other.
#[tokio::test(flavor = "current_thread")]
async fn only_a_socket_that_asked_for_projects_is_sent_them() {
    use plakd_wire_types::projects::{ProjectDraft, Repository};

    let sockets = sockets(json!({}));
    let asked = peer(&sockets, "asked", json!({}));
    sockets
        .run(|home| {
            home.project_directory(&DirectoryProjection {
                proto: 1,
                stream: Stream {
                    src: "tree:t".into(),
                    dst: "home".into(),
                },
                revision: 1,
                body: Some(json!({"session":"t","node":{"tree_id":"t","agent_id":"root"},
                    "workspace":"/work/plak/crates","runner":{"name":"runner","runner_id":"machine",
                    "workspace_root":"/work/plak","workspace_cwd":"/work/plak"},"status":"completed",
                    "created_at":1000,"updated_at":1000,"archived":false})),
            })
        })
        .unwrap();
    let watch = json!({"op": "watch_sessions", "include_archived": true});
    for (socket, caps) in [(0, json!([])), (asked, json!(["projects", "unheard_of"]))] {
        let hello = json!({"frame": "hello", "proto": 14, "binary_id": "client", "caps": caps});
        sockets
            .route(&socket, &hello.to_string(), true, false)
            .await
            .unwrap();
        sockets
            .route(&socket, &request(7, &watch), false, false)
            .await
            .unwrap();
    }
    let plain = sent(&sockets);
    assert_eq!(tags(&plain), [["welcome"], ["response"], ["directory"]]);
    assert!(!plain[0][0].to_string().contains("projects"), "{plain:?}");
    assert!(!plain[2][0].to_string().contains("project"), "{plain:?}");
    let named = peer_sent(&sockets, asked);
    let caps = named[0][0]["caps"].as_array().unwrap();
    assert!(caps.contains(&json!("projects")), "{caps:?}");
    assert_eq!(named[2][0]["frame"], "directory");
    assert!(!named[2][0].to_string().contains("project\""), "{named:?}");

    let draft = ProjectDraft {
        name: "Plak".into(),
        repository: Repository::parse("https://github.com/n0xmare/plak").unwrap(),
        folders: vec![plakd_wire_types::projects::ProjectFolder {
            runner_id: "machine".into(),
            path: "/work/plak".into(),
        }],
        profile: None,
        needs: Vec::new(),
    };
    let id = "00000000-0000-4000-8000-0000000000a1";
    sockets
        .run(|home| home.put_project(id, 0, &draft, NOW).map(drop))
        .unwrap();
    sockets.projects_changed().unwrap();
    settle(&sockets).await;
    assert_eq!(sent(&sockets), NOTHING, "the other socket is left alone");
    let named = peer_sent(&sockets, asked);
    assert_eq!(tags(&named), [["directory"]]);
    let row = &named[0][0]["rows"][0];
    assert_eq!(
        row["project"],
        json!({"id": id, "name": "Plak"}),
        "{named:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn every_socket_that_asked_is_told_which_account_was_signed_in() {
    let sockets = sockets(json!({}));
    let others = [("one", "ada"), ("two", "grace")]
        .map(|(conn, principal)| peer(&sockets, conn, json!({"principal": principal})));
    admit(&sockets, &["ada", "grace"]);
    for (socket, caps) in [
        (0, json!([])),
        (others[0], json!(["sign_ins"])),
        (others[1], json!(["sign_ins"])),
    ] {
        let hello = json!({"frame": "hello", "proto": 14, "binary_id": "client", "caps": caps});
        sockets
            .route(&socket, &hello.to_string(), true, false)
            .await
            .unwrap();
    }
    sent(&sockets);
    for socket in others {
        peer_sent(&sockets, socket);
    }
    sockets.signed_in("claude", true).unwrap();
    sockets.signed_in("codex/work", false).unwrap();
    settle(&sockets).await;
    assert_eq!(sent(&sockets), NOTHING, "the other socket is left alone");
    for socket in others {
        assert_eq!(
            peer_sent(&sockets, socket).concat(),
            [
                json!({"frame": "sign_in", "account": "claude", "known": true}),
                json!({"frame": "sign_in", "account": "codex/work", "known": false}),
            ]
        );
    }
}

/// The child transcript a client shows, by applying each frame as it came.
#[derive(Default)]
struct Screen(BTreeMap<RowKey, String>);

impl Screen {
    /// Applies the batches one socket was sent; answers how many live text
    /// chunks they held.
    fn apply(&mut self, sent: Vec<Vec<Value>>) -> usize {
        let mut chunks = 0;
        let key = |key: &Value| serde_json::from_value::<RowKey>(key.clone()).unwrap();
        let row = |item: &Value| {
            let text = item["row"]["text"].as_str().unwrap().to_owned();
            (key(&item["key"]), text)
        };
        for frame in sent.concat() {
            if frame["frame"] == "snapshot" && frame["scope"] == json!({"agent": "c1"}) {
                self.0 = frame["items"].as_array().unwrap().iter().map(row).collect();
            }
            let body = &frame["observation"]["body"];
            match frame["observation"]["kind"].as_str() {
                Some("transcript_patch") => {
                    for gone in body["deletes"].as_array().unwrap() {
                        assert!(
                            self.0.remove(&key(gone)).is_some(),
                            "deletes an unknown row"
                        );
                    }
                    self.0
                        .extend(body["upserts"].as_array().unwrap().iter().map(row));
                }
                Some("agent_transcript_stream") => {
                    chunks += 1;
                    assert_eq!(body["agent"], "c1");
                    let row = key(&body["row"]);
                    if body["offset"] == 0 {
                        assert!(!self.0.contains_key(&row), "starts a row it shows");
                        self.0.insert(row, String::new());
                    }
                    let text = self.0.get_mut(&row).expect("extends an unknown row");
                    assert_eq!(body["offset"], text.len());
                    text.push_str(body["text"].as_str().unwrap());
                    assert_eq!(body["end"], text.len());
                }
                _ => {}
            }
        }
        chunks
    }

    fn rows(&self) -> Vec<&str> {
        self.0.values().map(String::as_str).collect()
    }
}

/// Sends live text of the child's line, whose reply started past `after`.
fn child_text(sockets: &HomeSockets<Host>, revision: u64, after: u64, text: &str, settled: bool) {
    let chunk = json!([{"kind": "text", "turn": TURN, "segment": after, "after": after,
        "text": text, "settled": settled}]);
    let kind = sockets
        .keep_deltas(&format!("tree:{TREE}"), "l2", revision, &chunk.to_string())
        .unwrap();
    assert_eq!(kind, "applied");
}

#[tokio::test(flavor = "current_thread")]
async fn an_open_childs_text_streams_to_each_viewer_and_is_shown_once() {
    let sockets = attached(None);
    let host = sockets.host();
    let updates = json!({"caps": ["agent_updates"]});
    let phone = peer(&sockets, "phone", updates.clone());
    let old = peer(&sockets, "old", json!({}));
    let desk = peer(&sockets, "desk", updates);
    let row = |anchor| RowKey::new(anchor, Lane::Runtime, 0);
    let child = |revision, cursor, turn, replies: &[(u64, &str)]| {
        let mut rows = BTreeMap::from([(row(1), TranscriptRow::user("look"))]);
        for (anchor, text) in replies {
            rows.insert(row(*anchor), TranscriptRow::assistant((*text).to_owned()));
        }
        *host.child.borrow_mut() = Some(Child {
            revision,
            cursor,
            turn,
            rows,
        });
    };
    child(5, 1, Some(TURN), &[]);
    host.answer(
        "wire_attach",
        Some(json!({"seq": 5, "line": "l1", "turn": null, "frames": []})),
    );
    let open = json!({"kind": "open_agent_transcript", "body": {"agent_id": "c1"}});
    let resync = json!({"kind": "resync_transcript", "body": {"scope": {"agent": "c1"}}});
    let ask = async |socket: usize, id: u64, what: &Value| {
        let what = intent(id, what, &[]);
        sockets.route(&socket, &what, false, false).await.unwrap();
    };
    let live = || Noted {
        live: true,
        ..Noted::default()
    };
    let committed = || Noted {
        committed: true,
        ..Noted::default()
    };
    let mut screens: BTreeMap<usize, Screen> = BTreeMap::new();
    let mut show = |socket: usize| {
        let screen = screens.entry(socket).or_default();
        let chunks = screen.apply(peer_sent(&sockets, socket));
        let rows: Vec<String> = screen.rows().into_iter().map(str::to_owned).collect();
        (chunks, rows.join("|"))
    };
    let shows = |chunks: usize, rows: &str| (chunks, rows.to_owned());

    // The desk sees the text as it streams; the phone opens in the middle
    // and has all of it at once.
    ask(desk, 1, &open).await;
    ask(old, 1, &open).await;
    child_text(&sockets, 1, 1, "Caf", false);
    sockets.refreshed(&desk, live()).await.unwrap();
    assert_eq!(show(desk), shows(1, "look|Caf"));
    ask(phone, 1, &open).await;
    assert_eq!(show(phone), shows(1, "look|Caf"));
    host.object_reads.take();
    child_text(&sockets, 2, 1, "é ☕", false);
    for viewer in [desk, phone, old] {
        sockets.refreshed(&viewer, live()).await.unwrap();
    }
    assert_eq!(show(desk), shows(1, "look|Café ☕"));
    assert_eq!(show(phone), shows(1, "look|Café ☕"));
    // A client that did not name the capability is sent no live text.
    assert_eq!(show(old), shows(0, "look"));
    // Text for a row the client shows reads no Tree.
    assert_eq!(host.object_reads.take(), []);

    // The commit replaces the live row, whether or not the client saw the
    // end of the reply before it; what still arrives of it adds nothing.
    child_text(&sockets, 3, 1, "!", true);
    sockets.refreshed(&desk, live()).await.unwrap();
    assert_eq!(show(desk), shows(1, "look|Café ☕!"));
    child(6, 2, Some(TURN), &[(2, "Café ☕!")]);
    for viewer in [desk, phone, old] {
        sockets.refreshed(&viewer, committed()).await.unwrap();
        assert_eq!(show(viewer), shows(0, "look|Café ☕!"));
        sockets.refreshed(&viewer, live()).await.unwrap();
        assert_eq!(show(viewer), shows(0, "look|Café ☕!"));
    }

    // The next reply is its own row, whole again after a resync, and a
    // commit it does not belong to leaves it.
    child_text(&sockets, 4, 3, "Next", false);
    sockets.refreshed(&desk, live()).await.unwrap();
    assert_eq!(show(desk), shows(1, "look|Café ☕!|Next"));
    ask(desk, 2, &resync).await;
    assert_eq!(show(desk), shows(1, "look|Café ☕!|Next"));
    child(7, 3, Some(TURN), &[(2, "Café ☕! ")]);
    sockets.refreshed(&desk, committed()).await.unwrap();
    assert_eq!(show(desk), shows(0, "look|Café ☕! |Next"));

    // A turn that ends without saving it takes the text away, though the
    // child's transcript did not move.
    child(8, 3, None, &[(2, "Café ☕! ")]);
    sockets.refreshed(&desk, committed()).await.unwrap();
    assert_eq!(show(desk), shows(0, "look|Café ☕! "));
    child_text(&sockets, 5, 3, " late", false);
    sockets.refreshed(&desk, live()).await.unwrap();
    assert_eq!(show(desk), shows(0, "look|Café ☕! "));
}

/// Tells Home what the turn of `agent`, on the line `l-<agent>`, does.
fn doing(sockets: &HomeSockets<Host>, agent: &str, revision: u64, action: Option<&str>) {
    let progress = action.map(|action| {
        json!({"turn_id": TURN, "activity": action, "credential_wait": null, "tool_calls": 1,
            "last_activity_unix_ms": 7, "input_tokens": 0, "output_tokens": 0,
            "reasoning_tokens": 0, "cached_input_tokens": 0, "cache_write_tokens": 0})
    });
    let chunk = json!([{"kind": "activity", "agent": agent, "progress": progress}]);
    let tree = format!("tree:{TREE}");
    let line = format!("l-{agent}");
    let kept = sockets.deltas_changed(&tree, &line, revision, &chunk.to_string());
    assert_eq!(kept.unwrap(), "applied");
}

/// Busy agents cost a client one small frame per interval, however many of
/// them change and however often, and none of them resends the tree.
#[tokio::test(flavor = "current_thread")]
async fn what_agents_do_is_gathered_and_sent_without_the_tree() {
    let sockets = attached(None);
    let host = sockets.host();
    let new = peer(&sockets, "new", json!({"caps": ["agent_updates"]}));
    let old = peer(&sockets, "old", json!({}));
    let agents: Vec<String> = (1..=25).map(|n| format!("c{n}")).collect();
    let tree = |revision: u64, idle: &str| {
        let mut tree = topology_tree(revision);
        let agents = agents.iter().map(|agent| {
            let mut node = node(agent.clone(), "running", None, 0, 40);
            node["active_turn"] = json!(agent != idle);
            node
        });
        tree["nodes"] = agents.collect();
        Some(tree)
    };
    // Each connection asks for the tree, which shows what is known by then.
    doing(&sockets, "c1", 1, Some("Thinking"));
    doing(&sockets, "c2", 1, Some("Thinking"));
    host.answer("topology", tree(3, "c2"));
    let refresh = json!({"kind": "refresh_topology_tree"});
    for socket in [new, old] {
        let ask = intent(1, &refresh, &[]);
        sockets.route(&socket, &ask, false, false).await.unwrap();
        let sent = peer_sent(&sockets, socket).concat();
        let nodes = &sent[1]["observation"]["body"]["nodes"];
        assert_eq!(nodes[0]["live_progress"]["activity"], "Thinking");
        // An agent whose turn is over does nothing, whatever was last heard.
        assert_eq!(nodes[1]["live_progress"], Value::Null);
    }
    settle(&sockets).await;
    assert!(
        peer_sent(&sockets, new).is_empty(),
        "the tree said it already"
    );
    host.object_reads.take();

    for revision in 2..=40 {
        for agent in &agents {
            let action = format!("Running step {revision}");
            doing(&sockets, agent, revision, Some(&action));
        }
    }
    doing(&sockets, "c7", 41, None);
    settle(&sockets).await;
    let sent = peer_sent(&sockets, new).concat();
    assert_eq!(sent.len(), 1, "one frame for every change");
    let observation = &sent[0]["observation"];
    assert_eq!(observation["kind"], "agent_activity");
    let told = observation["body"].as_array().unwrap();
    assert_eq!(told.len(), 25);
    for agent in told {
        let expected = if agent["agent"] == "c7" {
            Value::Null
        } else {
            json!("Running step 40")
        };
        assert_eq!(agent["progress"]["activity"], expected, "{agent}");
    }
    // Only the agent that changed is named next.
    doing(&sockets, "c3", 41, Some("Writing"));
    settle(&sockets).await;
    let sent = peer_sent(&sockets, new).concat();
    let told = sent[0]["observation"]["body"].as_array().unwrap();
    assert_eq!((told.len(), &told[0]["agent"]), (1, &json!("c3")));

    assert_eq!(peer_sent(&sockets, old), NOTHING);
    assert_eq!(
        host.object_reads.take(),
        [],
        "no tree or transcript is read"
    );
}

/// A tree is sent whole, so its size holds the next one back: a client gets
/// the first change at once and then only the newest, whatever happened in
/// between, and the last change always reaches it.
#[tokio::test(flavor = "current_thread")]
async fn a_busy_tree_is_paced_and_its_last_change_always_arrives() {
    let sockets = attached(None);
    let host = sockets.host();
    host.answer("wire_attach", Some(committed_view(6, false)));
    let tree = |revision: u64| {
        let mut tree = topology_tree(revision);
        tree["nodes"] = (0..25)
            .map(|n| node(format!("c{n}"), "running", None, 0, 400))
            .collect();
        Some(tree)
    };
    let revisions = |frames: Vec<Vec<Value>>| -> Vec<u64> {
        let trees = frames.concat().into_iter();
        trees
            .filter(|frame| frame["observation"]["kind"] == "topology_navigator_snapshot")
            .map(|frame| frame["observation"]["body"]["revision"].as_u64().unwrap())
            .collect()
    };
    host.answer("topology", tree(1));
    let ask = intent(1, &json!({"kind": "refresh_topology_tree"}), &[]);
    sockets.route(&0, &ask, false, false).await.unwrap();
    let bytes = sent(&sockets)[1][0].to_string().len();
    let pause = i64::try_from(bytes / 50).unwrap();
    let started = host.now.get();
    let committed = || Noted {
        committed: true,
        ..Noted::default()
    };

    // Forty commits, a quarter of the pause apart.
    let mut shown = Vec::new();
    for revision in 2..=41 {
        host.answer("topology", tree(revision));
        host.now
            .set(started + (i64::try_from(revision).unwrap() - 1) * pause / 4);
        sockets.refreshed(&0, committed()).await.unwrap();
        shown.extend(revisions(sent(&sockets)));
    }
    assert!((8..=10).contains(&shown.len()), "{shown:?}");
    assert_eq!(host.tasks.borrow().len(), 1, "one timer for what is left");
    host.answer("topology", tree(42));
    sockets.refreshed(&0, committed()).await.unwrap();
    settle(&sockets).await;
    assert_eq!(revisions(sent(&sockets)), [42]);
}

/// A client that asks for the tree again and again waits no longer for the
/// next change than one that asked once, and another client of the same tree
/// waits only for its own.
#[tokio::test(flavor = "current_thread")]
async fn a_client_behind_on_the_tree_waits_for_its_own_turn_alone() {
    let sockets = attached(None);
    let host = sockets.host();
    let other = peer(&sockets, "other", json!({}));
    host.answer("wire_attach", Some(committed_view(6, false)));
    let tree = |revision: u64| {
        let mut tree = topology_tree(revision);
        tree["nodes"] = (0..25)
            .map(|n| node(format!("c{n}"), "running", None, 0, 400))
            .collect();
        Some(tree)
    };
    let latest = |frames: Vec<Vec<Value>>| {
        let trees = frames.concat().into_iter();
        trees
            .filter(|frame| frame["observation"]["kind"] == "topology_navigator_snapshot")
            .map(|frame| frame["observation"]["body"]["revision"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    host.answer("topology", tree(1));
    let ask = |id| intent(id, &json!({"kind": "refresh_topology_tree"}), &[]);
    sockets.route(&other, &ask(1), false, false).await.unwrap();
    let bytes = peer_sent(&sockets, other)[1][0].to_string().len();
    let pause = i64::try_from(bytes / 50).unwrap();
    let started = host.now.get();
    host.now.set(started + pause - 50);
    for id in 1..=5 {
        sockets.route(&0, &ask(id), false, false).await.unwrap();
    }
    sent(&sockets);

    // Both are behind; the one due later is refreshed first.
    host.answer("topology", tree(2));
    let committed = || Noted {
        committed: true,
        ..Noted::default()
    };
    sockets.refreshed(&0, committed()).await.unwrap();
    sockets.refreshed(&other, committed()).await.unwrap();
    let mut timers = host.tasks.take();
    assert_eq!(timers.len(), 2, "one timer for each");
    timers.pop().unwrap().await;
    settle(&sockets).await;
    assert_eq!(host.now.get() - started, pause);
    assert_eq!(latest(peer_sent(&sockets, other)), [2]);
    assert_eq!(latest(sent(&sockets)), [] as [u64; 0]);
    // The asking client's own pause runs from its last answer.
    host.now.set(started + pause - 50);
    timers.pop().unwrap().await;
    settle(&sockets).await;
    assert_eq!(host.now.get() - started, 2 * pause - 50);
    assert_eq!(latest(sent(&sockets)), [2]);
}
