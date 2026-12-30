//! The hosted Home's protocol 14 connections: each admitted request is
//! routed here and answered with the frames `wire` encodes. The host
//! supplies the platform's sockets, clock and storage, and its calls to
//! the Tree and Line objects, through [`HomeHost`].

mod intake;
mod refresh;
mod uploads;

pub use intake::{Opened, Upgrade, principal_tag};
pub use refresh::{Changed, Noted};

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use plakd_wire_types::projects;
use plakd_wire_types::sign_in;
use plakd_wire_types::v14::{self, AGENT_UPDATES, BlobRefusal};
use plakd_wire_types::wire::{self, AttachmentId, RequestId, RequestRefusal, WireError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::lifecycle::LifecycleResult;
use super::wire::{self as frames, DirectoryWatch, GatewayAccount, ImageMeta, Request};
use super::{
    CloseNode, DirectoryProjection, IngressIdentity, MessageNode, NewSession, RowFields,
    SessionCreation, SessionStop, StagedImageInput, StopSession, SubmitMode, SubmitSession,
};
use crate::hosted::cloud::line::QueueEdit;
use crate::hosted::cloud::line::actor::LocalFuture;
use crate::hosted::cloud::sql::Database;
use crate::hosted::cloud::tree::{ControlReply, RootAccountRequest};
use crate::hosted::cloud::{Error, Result};
use plakd_wire_types::AccountChoiceRefusal;

/// The most bytes one send, or a socket's buffer, may hold.
const MAX_OUTPUT: u64 = 2 * 1024 * 1024;
/// The bytes a socket may be sent per second, averaged.
const MAX_OUTPUT_RATE: u64 = 4 * MAX_OUTPUT;
/// Admitted identities kept between settings changes.
const MAX_ADMITTED: usize = 64;

/// What a host platform supplies to the Home's connections: sockets,
/// storage and the clock, and calls to the Tree and Line objects.
pub trait HomeHost: 'static {
    /// The object's SQL database.
    type Database: Database;
    /// One accepted socket.
    type Socket;

    /// The object's database.
    fn database(&self) -> &Self::Database;

    /// Wall time in Unix milliseconds.
    fn now_ms(&self) -> i64;

    /// The text last saved on `socket`, or none when it has none.
    fn attachment(&self, socket: &Self::Socket) -> Result<Option<String>>;

    /// Saves `connection`, a `Connection`'s JSON, on `socket`, so it
    /// outlives hibernation.
    fn save(&self, socket: &Self::Socket, connection: &str) -> Result<()>;

    /// The bytes `socket` has buffered, or none when it is not open.
    fn buffered(&self, socket: &Self::Socket) -> Result<Option<u64>>;

    /// Sends `frames` on an open `socket`, in order.
    fn send(&self, socket: &Self::Socket, frames: &[String]) -> Result<()>;

    /// Closes `socket` with `code` and `reason`.
    fn close(&self, socket: &Self::Socket, code: u16, reason: &str) -> Result<()>;

    /// Accepts the socket of the upgrade being answered under `tag`; the
    /// platform answers the upgrade with its peer.
    fn accept(&self, tag: &str) -> Result<Self::Socket>;

    /// A fresh random UUID.
    fn random_id(&self) -> String;

    /// Runs `task` to its end after the current call returns.
    fn spawn(&self, task: LocalFuture<'static, ()>);

    /// The turn `tree`'s root runs, if any.
    fn root_turn<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>>;

    /// Applies `edit` to `line`'s queue: whether it applied, or none when
    /// the line did not take it.
    fn edit_queue<'a>(
        &'a self,
        line: &'a str,
        edit: &'a QueueEdit,
    ) -> LocalFuture<'a, Result<Option<bool>>>;

    /// Resolves after `ms` milliseconds.
    fn sleep(&self, ms: u32) -> LocalFuture<'_, ()>;

    /// `tree`'s committed tree as the navigator's view (JSON), or none
    /// when it is gone.
    fn topology<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>>;

    /// `tree`'s answer (JSON) to `read` (JSON) of its node `agent`, or none
    /// when the node is gone.
    fn wire_attach<'a>(
        &'a self,
        tree: &'a str,
        agent: &'a str,
        read: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>>;

    /// Where `tree` reads `call` of its child `agent`, or of its root
    /// (JSON); none when the tree is gone.
    fn call_target<'a>(
        &'a self,
        tree: &'a str,
        agent: Option<&'a str>,
        call: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>>;

    /// `tree`'s answer (JSON) to `read` (JSON) of its child `agent`'s
    /// transcript, or none when the child is gone.
    fn wire_agent<'a>(
        &'a self,
        tree: &'a str,
        agent: &'a str,
        read: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>>;

    /// `line`'s queue with the mark it was read at (JSON), or none.
    fn queue<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<Option<String>>>;

    /// The object's open sockets.
    fn sockets(&self) -> Result<Vec<Self::Socket>>;

    /// Arm for `at_ms` (Unix milliseconds) only if no alarm exists or this is sooner.
    fn arm(&self, at_ms: i64) -> LocalFuture<'_, Result<()>>;

    /// What `line`'s committed history holds for `call` (JSON), or none.
    fn call_detail<'a>(
        &'a self,
        line: &'a str,
        call: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>>;

    /// `tree`'s fork source (JSON), or none while its root is busy.
    fn fork_source<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>>;

    /// `line`'s export reply for its committed `head`, as the line wrote it.
    fn export_history<'a>(
        &'a self,
        line: &'a str,
        head: &'a str,
    ) -> LocalFuture<'a, Result<String>>;

    /// `line`'s answer (JSON) to the paid compaction `operation`.
    fn compact<'a>(
        &'a self,
        line: &'a str,
        operation: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>>;

    /// Whether `tree` was quiet and now closes its lines for a delete.
    fn close_for_delete<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<bool>>;

    /// `tree`'s root line object, once it has one.
    fn root_line<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>>;

    /// Has `line` deliver its committed facts now; answers whether no
    /// turn runs.
    fn deliver_now<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<bool>>;

    /// Requests erasure and returns the Tree's reply as JSON.
    fn forget<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>>;
}

/// Control plane used by the socket dispatcher, implemented by the actor.
pub trait HomeBinding {
    /// Each paired runner's presence and last reported roots, by name.
    fn runner_presence(&self) -> LocalFuture<'_, Result<BTreeMap<String, frames::RunnerPresence>>>;

    /// The gateway's accounts and whether each is ready; none when the
    /// gateway is unconfigured, refuses or is slow.
    fn option_accounts(&self) -> LocalFuture<'_, Result<Option<Vec<GatewayAccount>>>>;

    /// Reserves `request` with `images` in Home's outbox for its Tree and
    /// delivers it.
    fn submit_session<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a SubmitSession,
        images: &'a [StagedImageInput],
    ) -> LocalFuture<'a, Result<Submitted>>;

    /// Reserves and delivers a new session, after reading the runner's
    /// verdict on its workspace. Over connection `conn` it does not hold up
    /// what follows for one stalled creation after another.
    fn new_session<'a>(
        &'a self,
        conn: Option<&'a str>,
        identity: &'a IngressIdentity,
        request: &'a NewSession,
    ) -> LocalFuture<'a, Result<SessionCreation>>;

    /// Reserves and delivers an exact-turn stop.
    fn stop_session<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a StopSession,
    ) -> LocalFuture<'a, Result<SessionStop>>;

    /// Reserves and delivers a topology request on a node.
    fn node_request<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        kind: NodeRequest,
        request: &'a CloseNode,
    ) -> LocalFuture<'a, Result<SessionStop>>;

    /// Reserves and delivers the user's message to a sub-agent.
    fn message_node<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a MessageNode,
    ) -> LocalFuture<'a, Result<Submitted>>;

    /// Reserves and delivers a request about the account `tree`'s root runs
    /// on, under `id`.
    fn root_account<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        id: &'a str,
        tree: &'a str,
        request: &'a RootAccountRequest,
    ) -> LocalFuture<'a, Result<SessionStop>>;

    /// Asks each line of `tree`, or of its node `agent`, to stop its
    /// processes, or the one `process`; answers the wire reply kind.
    fn stop_processes<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        stop: &'a ProcessStop,
    ) -> LocalFuture<'a, Result<String>>;

    /// Reserves and delivers a fork of an idle root, which waits over `conn`
    /// as a new session does.
    fn fork<'a>(
        &'a self,
        conn: Option<&'a str>,
        identity: &'a IngressIdentity,
        request: &'a ForkRequest,
    ) -> LocalFuture<'a, Result<SessionCreation>>;

    /// Drops the deleted `tree`'s hold on the history it was imported from.
    fn release_import<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<()>>;
}

/// A topology request an attached root sends about one of its nodes.
#[derive(Clone, Copy, Debug)]
pub enum NodeRequest {
    /// Close the node.
    Close,
    /// Interrupt the node's turn.
    Interrupt,
    /// Close every non-root node that has not ended.
    StopAll,
}

/// A stop of the processes of a session, or of one of its nodes.
#[derive(Debug, Deserialize, Serialize)]
pub struct ProcessStop {
    /// The session's tree.
    pub tree_id: String,
    /// The node, or none for the whole session.
    pub agent: Option<String>,
    /// The one process, `<line>:p<number>`, or none for every one.
    pub id: Option<String>,
    /// Whether the running turn is interrupted too.
    #[serde(default)]
    pub interrupt: bool,
}

/// A submission's receipt.
#[derive(Deserialize, Serialize)]
pub struct Submitted {
    /// Whether this request id was already reserved.
    #[serde(default)]
    pub duplicate: bool,
    /// The receipt.
    #[serde(flatten)]
    pub receipt: SessionStop,
}

/// A fork of an idle root, in the encoding of [`super::ForkSession`]. The
/// source passes through as the source's Tree wrote it.
#[derive(Debug, Serialize)]
pub struct ForkRequest {
    /// Client UUID for this fork action.
    pub request_id: String,
    /// The source session's tree.
    pub tree_id: String,
    /// The account the client expects the fork to keep, if it named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The source root's head and frozen binding.
    pub source: Value,
    /// The source line's seed commitment for that head.
    pub history_digest: String,
}

/// One socket's state, saved on the socket across hibernation. The field
/// names are the saved encoding.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    /// This connection's id, which scopes its request ids and uploads.
    pub conn: String,
    /// Verified principal.
    pub principal: String,
    /// Verified expiry in Unix seconds.
    pub exp: i64,
    /// The Home generation that admitted `hello`; none before it.
    pub generation: Option<String>,
    /// When `hello` must have arrived, until it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hello_by: Option<i64>,
    /// The next attachment id.
    pub next: AttachmentId,
    /// The attached node.
    pub node: Option<Attached>,
    /// The directory subscription.
    pub watch: Option<Watch>,
    /// Output bytes charged against the rate, decaying over time.
    pub output_bytes: f64,
    /// When `output_bytes` was last charged.
    pub output_at: i64,
    /// The Home generation this connection was last refreshed in; another
    /// one means Home woke since, and the client needs everything again.
    #[serde(default)]
    pub checked: Option<String>,
    /// When a refresh that failed or needs a line's queue is retried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<i64>,
    /// The request ids seen, as inclusive ranges in order.
    #[serde(with = "intake::id_ranges")]
    pub ids: Vec<[RequestId; 2]>,
    /// Requests the rate still allows, refilling over time.
    pub rate: f64,
    /// When `rate` was last charged.
    pub rate_at: i64,
    /// The optional functions both sides named, as `welcome` answered them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caps: Vec<String>,
    /// Saved fields Home does not read, kept as they were.
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

impl Connection {
    fn extended(&self) -> bool {
        self.rest.get("extensions") == Some(&Value::Bool(true))
    }

    /// The directory row fields this connection asked for.
    fn row_fields(&self) -> RowFields {
        RowFields {
            extended: self.extended(),
            projects: self.caps.iter().any(|cap| cap == projects::CAPABILITY),
        }
    }

    /// Whether the client reads sub-agents' live text and activity.
    fn agent_updates(&self) -> bool {
        self.caps.iter().any(|cap| cap == AGENT_UPDATES)
    }

    /// The client named [`v14::AGENT_RESULTS`] in its hello.
    fn takes_agent_results(&self) -> bool {
        self.caps.iter().any(|cap| cap == v14::AGENT_RESULTS)
    }

    /// The client named [`v14::QUEUE_ANSWERS`] in its hello.
    fn takes_queue_answers(&self) -> bool {
        self.caps.iter().any(|cap| cap == v14::QUEUE_ANSWERS)
    }

    /// The client named [`v14::ROW_ORIGINS`] in its hello.
    fn takes_row_origins(&self) -> bool {
        self.caps.iter().any(|cap| cap == v14::ROW_ORIGINS)
    }

    /// The client named [`v14::ROOT_ACCOUNT_CAP`] in its hello.
    fn takes_root_account(&self) -> bool {
        self.caps.iter().any(|cap| cap == v14::ROOT_ACCOUNT_CAP)
    }

    /// The client named [`sign_in::CAPABILITY`] in its hello.
    fn takes_sign_ins(&self) -> bool {
        self.caps.iter().any(|cap| cap == sign_in::CAPABILITY)
    }

    /// Rows refuse fields they do not know, so only a client that asked is
    /// told a session's account and when it goes on by itself.
    fn shown(&self, mut rows: Vec<DirectoryProjection>) -> Vec<DirectoryProjection> {
        if self.takes_root_account() {
            return rows;
        }
        let rows_of = rows.iter_mut().filter_map(|row| row.body.as_mut());
        for row in rows_of.filter_map(Value::as_object_mut) {
            row.remove("account");
            let reasons = row.get_mut("attention").and_then(Value::as_array_mut);
            for reason in reasons.into_iter().flatten() {
                if let Some(reason) = reason.as_object_mut() {
                    reason.remove("continue_at");
                }
            }
        }
        rows
    }
}

/// The node a connection is attached to.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Attached {
    /// Attached session's tree.
    pub tree_id: String,
    /// Attached node.
    pub agent_id: String,
    /// Attachment id.
    pub attachment: AttachmentId,
    /// Last frame sequence sent on this attachment.
    pub seq: u64,
    /// The turn the client was last shown running, if any.
    pub turn: Option<String>,
    /// Baselines sent on this attachment.
    #[serde(default)]
    pub baselines: u64,
    /// The committed cursor the client holds.
    #[serde(default)]
    pub cursor: Option<String>,
    /// The latest root turn that ended, as the client was shown it.
    #[serde(default)]
    pub terminal: Option<String>,
    /// The node's line object, once the Tree named it.
    #[serde(default)]
    pub line: Option<String>,
    /// The live revision the client was shown.
    #[serde(default)]
    pub live: u64,
    /// The client's live row length in bytes; none until a seed starts one.
    #[serde(default, rename = "liveBytes")]
    pub live_bytes: Option<u64>,
    /// The live revision that started the segment the live row shows.
    #[serde(default, rename = "liveStart")]
    pub live_start: Option<u64>,
    /// The bytes of that segment the client was sent.
    #[serde(default, rename = "liveOffset")]
    pub live_offset: u64,
    /// The account budget the turn's model request was shown waiting on.
    #[serde(default)]
    pub waiting: Option<String>,
    /// The digest of the queue view the client was last sent; the view
    /// itself can outgrow the socket's attachment.
    #[serde(default)]
    pub queue: Option<String>,
    /// That view's place among those of its line.
    #[serde(default, rename = "queueMark", skip_serializing_if = "Option::is_none")]
    queue_mark: Option<refresh::Mark>,
    /// The tree revision the client was last sent, once it asked for one.
    #[serde(
        default,
        rename = "topologyRev",
        skip_serializing_if = "Option::is_none"
    )]
    pub topology_rev: Option<u64>,
    /// When the next agent tree and usage may be sent, in Unix milliseconds.
    #[serde(default, rename = "treeAt")]
    pub tree_at: i64,
    /// The last change of its agents' activity the client was sent.
    #[serde(default)]
    pub activity: u64,
    /// The child transcript shown on this root attachment.
    #[serde(default)]
    pub agent: Option<OpenAgent>,
    /// Saved fields Home does not read, kept as they were.
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

/// A child transcript open on a root attachment.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct OpenAgent {
    /// The child.
    pub id: String,
    /// What the last view of it returned, opaque here; none before one.
    pub mark: Option<String>,
    /// The child's line object, once a view named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    /// That line's live revision the client was brought up to.
    #[serde(default)]
    pub live: u64,
    /// The reply the client shows as a live row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown: Option<frames::LiveReply>,
    /// The bytes of that reply the client was sent.
    #[serde(default)]
    pub sent: u64,
}

impl Attached {
    /// The attached node's line, once the Tree named it.
    #[must_use]
    pub fn line(&self) -> Option<&str> {
        self.line.as_deref()
    }

    fn root(&self) -> bool {
        self.tree_id == self.agent_id
    }
}

/// A connection's directory subscription.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Watch {
    /// Attachment id.
    pub attachment: AttachmentId,
    /// Last directory frame sequence sent.
    pub seq: u64,
    /// Whether archived sessions are shown.
    pub include_archived: bool,
}

/// The Home's connections over one host.
pub use super::actor::HomeActor as HomeSockets;

#[derive(Default)]
pub(super) struct SocketState {
    /// Identities the current settings admit, by principal and expiry.
    admitted: RefCell<HashSet<(String, i64)>>,
    closing: RefCell<HashSet<String>>,
    /// What Lines last sent about their live text, waits and queues.
    live: RefCell<refresh::Live>,
    /// Each connection's pending messages and changes, by connection id,
    /// while it drains.
    work: RefCell<HashMap<String, intake::Work>>,
    /// The Tree whose directory row a connection's creation last waited for
    /// in vain, by connection id. The row may have come since.
    pub(super) overdue: RefCell<HashMap<String, String>>,
}

impl<H: HomeHost> HomeSockets<H>
where
    Self: HomeBinding,
{
    /// Forgets admissions after a committed settings write.
    pub fn settings_changed(&self) {
        self.wire.admitted.borrow_mut().clear();
    }

    /// Answers `inbound` on `connection`, then saves it on `socket`.
    ///
    /// # Errors
    /// Fails, after any answer and with the connection saved, when a
    /// request without an id fails or a failed request's refusal cannot be
    /// sent, and when the connection cannot be saved.
    async fn answer(
        &self,
        socket: &H::Socket,
        connection: &mut Connection,
        inbound: Inbound,
    ) -> Result<()> {
        // The work's error comes first; the connection is saved anyway.
        let (id, request, duplicate) = match inbound {
            Inbound::Hello(line) => {
                let outcome = self.hello(socket, connection, &line);
                return outcome.and(self.save(socket, connection));
            }
            Inbound::Request {
                id,
                request,
                duplicate,
            } => (id, request, duplicate),
        };
        if duplicate && let Some(id) = id {
            let outcome = frames::duplicate_pending(id)
                .map_err(Error::from)
                .and_then(|frame| self.send(socket, connection, &[frame]));
            return outcome.map(drop).and(self.save(socket, connection));
        }
        let mut exchange = Exchange {
            sockets: self,
            socket,
            connection,
            id,
            answered: false,
        };
        let result = exchange.serve(*request).await;
        let answered = exchange.answered;
        let outcome = match (result, id) {
            (Ok(()), _) => Ok(()),
            (Err(error), None) => Err(error),
            // A connection that lost its answer rereads or recovers on reconnect.
            (Err(_), Some(id)) if !answered => frames::reply_refused(id)
                .map_err(Error::from)
                .and_then(|refused| self.send(socket, connection, &[refused]))
                .map(drop),
            (Err(_), Some(_)) => Ok(()),
        };
        outcome.and(self.save(socket, connection))
    }

    /// Drops what a closed `socket` was uploading.
    ///
    /// # Errors
    /// Fails when the uploads cannot be dropped.
    pub fn closed(&self, socket: &H::Socket) -> Result<()> {
        // Only the connection id need be readable to find its uploads.
        let Some(text) = self.host.attachment(socket)? else {
            return Ok(());
        };
        let saved: Value = serde_json::from_str(&text)?;
        let Some(conn) = saved.get("conn").and_then(Value::as_str) else {
            return Ok(());
        };
        self.wire.overdue.borrow_mut().remove(conn);
        self.run(|home| home.forget_uploads(conn))
    }

    /// Refuses and closes `connection`, whose `hello` is late.
    fn hello_timeout(&self, socket: &H::Socket, mut connection: Connection) -> Result<()> {
        let outcome = self.hello(socket, &mut connection, "");
        outcome.and(self.save(socket, &connection))
    }

    /// The connection saved on `socket`, or none when it has none.
    fn connection(&self, socket: &H::Socket) -> Result<Option<Connection>> {
        let Some(text) = self.host.attachment(socket)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&text)?))
    }

    fn save(&self, socket: &H::Socket, connection: &Connection) -> Result<()> {
        self.host.save(socket, &serde_json::to_string(connection)?)
    }

    fn hello(&self, socket: &H::Socket, connection: &mut Connection, line: &str) -> Result<()> {
        match frames::hello(&self.home, line, &self.binary)? {
            Ok((welcome, caps)) => {
                if self.send(socket, connection, &[welcome])? {
                    connection.caps = caps;
                    connection.generation = Some(self.home.generation().to_string());
                    connection.hello_by = None;
                }
            }
            Err(refused) => {
                if self.send(socket, connection, &[refused])? {
                    self.host.close(socket, 1008, "")?;
                }
            }
        }
        Ok(())
    }

    /// Sends `frames` if the connection is still admitted and within its
    /// output bounds; otherwise closes it. Answers whether it sent.
    fn send(
        &self,
        socket: &H::Socket,
        connection: &mut Connection,
        frames: &[String],
    ) -> Result<bool> {
        let Some(buffered) = self.host.buffered(socket)? else {
            return Ok(false);
        };
        let now = self.host.now_ms();
        if !self.allows(connection, now)? {
            self.host.close(socket, 1008, "access revoked")?;
            return Ok(false);
        }
        let bytes = frames.iter().map(|frame| frame.len() as u64).sum::<u64>();
        #[expect(
            clippy::cast_precision_loss,
            reason = "byte counts and elapsed milliseconds stay far below 2^53"
        )]
        {
            let decayed = connection.output_bytes
                - (now - connection.output_at) as f64 * (MAX_OUTPUT_RATE as f64 / 1000.0);
            connection.output_bytes = decayed.max(0.0) + bytes as f64;
        }
        connection.output_at = now;
        #[expect(
            clippy::cast_precision_loss,
            reason = "the rate bound is far below 2^53"
        )]
        let over_rate = connection.output_bytes > MAX_OUTPUT_RATE as f64;
        if bytes > MAX_OUTPUT || buffered.saturating_add(bytes) > MAX_OUTPUT || over_rate {
            self.host.close(socket, 1008, "output queue full")?;
            return Ok(false);
        }
        self.host.send(socket, frames)?;
        Ok(true)
    }

    fn allows(&self, connection: &Connection, now: i64) -> Result<bool> {
        self.admits(&connection.principal, connection.exp, now)
    }

    // Within one settings revision an admitted identity stays admitted
    // until its assertion expires, so only a miss reads SQLite.
    fn admits(&self, principal: &str, exp: i64, now: i64) -> Result<bool> {
        let key = (principal.to_owned(), exp);
        if now < exp.saturating_mul(1000) && self.wire.admitted.borrow().contains(&key) {
            return Ok(true);
        }
        let identity = IngressIdentity {
            principal: principal.to_owned(),
            exp,
        };
        let allowed = self.run(|home| home.allows(&identity, now))?;
        if allowed {
            let mut admitted = self.wire.admitted.borrow_mut();
            if admitted.len() >= MAX_ADMITTED {
                admitted.clear();
            }
            admitted.insert(key);
        }
        Ok(allowed)
    }
}

/// What one message asks of its connection.
enum Inbound {
    /// The opening `hello`, as its text.
    Hello(String),
    /// A request, with its id if it has one; `duplicate` while another with
    /// its id is in flight.
    Request {
        id: Option<RequestId>,
        request: Box<Request>,
        duplicate: bool,
    },
}

/// One request being answered on one connection.
struct Exchange<'a, 'c, H: HomeHost> {
    sockets: &'a HomeSockets<H>,
    socket: &'a H::Socket,
    connection: &'c mut Connection,
    id: Option<RequestId>,
    answered: bool,
}

impl<H: HomeHost> Exchange<'_, '_, H>
where
    HomeSockets<H>: HomeBinding,
{
    async fn serve(&mut self, request: Request) -> Result<()> {
        match request {
            Request::EnableExtensions => {
                self.connection
                    .rest
                    .insert("extensions".into(), Value::Bool(true));
                self.ok(wire::Answer::Accepted { duplicate: false })?;
            }
            Request::Lookup(session) => {
                let Some(tree) = self.session_tree(&session)? else {
                    self.refuse(RequestRefusal::UnknownSession)?;
                    return Ok(());
                };
                let rows = self.sockets.run(|home| {
                    let fields = RowFields {
                        extended: true,
                        ..self.connection.row_fields()
                    };
                    home.directory_rows(Some(&tree), fields)
                })?;
                self.answer(frames::list(
                    self.request_id()?,
                    self.connection.shown(rows),
                    &frames::DirectoryRead {
                        runner: None,
                        workspace: None,
                        include_archived: true,
                    },
                )?)?;
            }
            Request::QueueItemRead {
                attachment,
                id,
                revision,
                offset,
            } => self.queue_item(attachment, id, revision, offset).await?,
            Request::Reply { text, discard } => {
                self.discard(&discard)?;
                self.send(&[text])?;
            }
            Request::Blob(chunk) => {
                let (conn, now) = (&self.connection.conn, self.sockets.host.now_ms());
                let refused = self
                    .sockets
                    .run(|home| home.push_upload(conn, &chunk, now))?;
                if !refused.is_empty() {
                    let frames = refused
                        .into_iter()
                        .map(|(id, reason)| frames::blob_refused(id, reason))
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    self.send(&frames)?;
                }
            }
            Request::Submit {
                attachment,
                client_id,
                request,
                blobs,
                images,
            } => {
                if self.attached(attachment, &blobs)?.is_some() {
                    self.submit(client_id, request, &blobs, &images).await?;
                }
            }
            Request::Mail {
                attachment,
                target,
                text,
                urgent,
                client_id,
            } => {
                // Mail to the root is a root submission: urgent steers its
                // running turn, otherwise it queues a follow-up or starts a
                // turn when idle. A sub-agent's is the tree's to deliver.
                let Some(node) = self.attached(attachment, &[])? else {
                    return Ok(());
                };
                if node.tree_id != node.agent_id {
                    self.refuse(root_only())?;
                } else if let Some(client_id) = client_id {
                    if target != node.tree_id {
                        let request = MessageNode {
                            request_id: client_id.to_string(),
                            tree_id: node.tree_id.clone(),
                            target,
                            text,
                        };
                        return self.message(client_id, request).await;
                    }
                    let mode = match (&node.turn, urgent) {
                        (None, _) => SubmitMode::Prompt,
                        (Some(_), true) => SubmitMode::Steer,
                        (Some(_), false) => SubmitMode::FollowUp,
                    };
                    let request = SubmitSession {
                        request_id: client_id.to_string(),
                        tree_id: String::new(),
                        text,
                        mode,
                        target_turn_id: None,
                        has_images: false,
                        images_digest: None,
                        mail: Some(urgent),
                    };
                    self.submit(client_id, request, &[], &[]).await?;
                } else {
                    self.malformed_input()?;
                }
            }
            Request::Create(request) => {
                let identity = self.identity();
                let conn = Some(self.connection.conn.as_str());
                let result = self.sockets.new_session(conn, &identity, &request).await?;
                self.answer(frames::creation(
                    self.request_id()?,
                    result,
                    self.connection.extended(),
                )?)?;
            }
            Request::Stop { session } => self.named_session(&session, false).await?,
            Request::Release { session } => self.named_session(&session, true).await?,
            Request::Interrupt { attachment } => {
                let Some(node) = self.root(attachment)? else {
                    return Ok(());
                };
                self.interrupt(node).await?;
            }
            Request::InterruptNode { attachment, target } => {
                let Some(node) = self.root(attachment)? else {
                    return Ok(());
                };
                // The root's own turn keeps its exact-turn interrupt.
                if target == node.tree_id {
                    self.interrupt(node).await?;
                } else {
                    self.node_request(NodeRequest::Interrupt, node, target)
                        .await?;
                }
            }
            Request::CloseNode { attachment, target } => {
                if let Some(node) = self.root(attachment)? {
                    self.node_request(NodeRequest::Close, node, target).await?;
                }
            }
            Request::RootAccount {
                attachment,
                request,
            } => {
                // A client that did not offer it cannot read the refusals.
                if !self.connection.takes_root_account() {
                    self.answer(frames::not_supported(self.request_id()?)?)?;
                    return Ok(());
                }
                if let Some(node) = self.root(attachment)? {
                    if let RootAccountRequest::Move { to, .. } = &request
                        && let Some(reason) = self.unready(to).await?
                    {
                        self.answer(frames::account_refused(self.request_id()?, reason)?)?;
                        return Ok(());
                    }
                    let result = self.root_account(&node.tree_id, &request).await?;
                    let frame = frames::control(self.request_id()?, result, false, None, false)?;
                    self.answer(frame)?;
                }
            }
            Request::StopAll { attachment } => {
                if let Some(node) = self.root(attachment)? {
                    let target = node.agent_id.clone();
                    self.node_request(NodeRequest::StopAll, node, target)
                        .await?;
                }
            }
            Request::StopProcesses {
                attachment,
                agent,
                process,
                interrupt,
            } => {
                let Some(node) = self.root(attachment)? else {
                    return Ok(());
                };
                // Home resolves each named node's Line through the Tree; the
                // Line stops its own jobs on its runner.
                let stop = ProcessStop {
                    tree_id: node.tree_id,
                    agent,
                    id: process,
                    interrupt,
                };
                let identity = self.identity();
                let kind = self.sockets.stop_processes(&identity, &stop).await?;
                match kind.as_str() {
                    "accepted" => {
                        self.ok(wire::Answer::Accepted { duplicate: false })?;
                    }
                    "unknown_node" => {
                        self.refuse(RequestRefusal::UnknownNode)?;
                    }
                    "refused" => self.refused()?,
                    "not_served" => {
                        self.refuse(RequestRefusal::Unsupported {
                            detail: "not supported by the hosted home".into(),
                        })?;
                    }
                    _ => self.unknown_outcome()?,
                }
            }
            Request::Close { text, code } => {
                if self.send(&[text])? {
                    self.sockets.host.close(self.socket, code, "")?;
                }
            }
            Request::Watch { include_archived } => {
                if self.connection.watch.is_some() {
                    self.refuse(RequestRefusal::OneInFlight)?;
                    return Ok(());
                }
                let attachment = self.connection.next;
                let mut watch = Watch {
                    attachment,
                    seq: 0,
                    include_archived,
                };
                let Some(snapshot) = self.watch_frame(&watch, None)? else {
                    self.refuse(RequestRefusal::SessionUnavailable {
                        detail: "directory exceeds one watch frame; use session_lookup".into(),
                    })?;
                    return Ok(());
                };
                if self.ok(wire::Answer::Watching { attachment })? && self.send(&[snapshot])? {
                    self.connection.next += 1;
                    watch.seq = 1;
                    self.connection.watch = Some(watch);
                }
            }
            Request::Unwatch { attachment } => {
                if self.connection.watch.as_ref().map(|watch| watch.attachment) == Some(attachment)
                {
                    self.connection.watch = None;
                    self.ok(wire::Answer::Detached)?;
                } else {
                    self.refuse(RequestRefusal::NotAttached)?;
                }
            }
            Request::Detach { attachment } => {
                if self.attached(attachment, &[])?.is_some() {
                    self.connection.node = None;
                    self.ok(wire::Answer::Detached)?;
                }
            }
            Request::Quit { attachment } => {
                if self.attached(attachment, &[])?.is_some() {
                    self.ok(wire::Answer::Accepted { duplicate: false })?;
                    self.send(&[frames::detached(attachment)?])?;
                    self.connection.node = None;
                }
            }
            Request::CloseAgent { attachment } => {
                if let Some(node) = self.attached(attachment, &[])? {
                    node.agent = None;
                    self.ok(wire::Answer::Accepted { duplicate: false })?;
                }
            }
            Request::List(read) => {
                let directory = self
                    .sockets
                    .run(|home| home.directory_rows(None, self.connection.row_fields()))?;
                let directory = self.connection.shown(directory);
                let frame = frames::list(self.request_id()?, directory, &read)?;
                self.send(&[frame])?;
            }
            Request::Options { workspace } => {
                let binding = self.sockets;
                // Both reads are bounded, and run together.
                let (presence, accounts) = futures_util::future::join(
                    binding.runner_presence(),
                    binding.option_accounts(),
                )
                .await;
                let (presence, accounts) = (presence?, accounts?);
                let now_secs = u64::try_from(self.sockets.host.now_ms().div_euclid(1000))
                    .map_err(|_| Error::Protocol("wall time before 1970"))?;
                let (settings, pins, directory) = self.sockets.run(|home| {
                    Ok((
                        home.settings()?.document,
                        home.runner_pins()?,
                        home.directory()?,
                    ))
                })?;
                let frame = frames::options(
                    self.request_id()?,
                    self.connection.extended(),
                    settings.as_ref(),
                    &pins,
                    &presence,
                    accounts.as_deref(),
                    directory,
                    workspace.as_ref(),
                    now_secs,
                )?;
                self.send(&[frame])?;
            }
            Request::Rename { session, title } => {
                let now = self.sockets.host.now_ms();
                match self
                    .sockets
                    .run(|home| home.rename_session(&session, title.as_deref(), now))?
                {
                    LifecycleResult::Renamed {
                        tree_id,
                        session,
                        title,
                    } => {
                        let reply = self.ok(wire::Answer::Renamed { session, title });
                        self.sockets.publish_lifecycle(&tree_id).await?;
                        reply?;
                    }
                    LifecycleResult::UnknownSession => {
                        self.refuse(RequestRefusal::UnknownSession)?;
                    }
                    LifecycleResult::InvalidTitle { reason } => {
                        self.refuse(RequestRefusal::SessionLifecycleRefused {
                            session,
                            reason: wire::LifecycleReason::InvalidTitle { kind: reason },
                        })?;
                    }
                    _ => self.malformed_input()?,
                }
            }
            Request::Archive { session, archived } => {
                let now = self.sockets.host.now_ms();
                let (identity, id) = (self.identity(), self.operation_id()?);
                // An archived session runs nothing, so it does not go on by
                // itself either: both are one commit, which Home's alarm
                // delivers when the call below does not.
                let cancel = RootAccountRequest::CancelContinue { turn: None };
                if archived {
                    self.sockets.arm(now + CANCEL_RETRY_MS).await?;
                }
                match self.sockets.run(|home| {
                    let result = home.archive_session(&session, archived, now)?;
                    if let LifecycleResult::ArchiveUpdated { tree_id, .. } = &result
                        && archived
                    {
                        let kept = home.root_account(&identity, &id, tree_id, &cancel, now)?;
                        if kept == SessionStop::Full {
                            return Err(Error::Protocol("Home holds too many requests"));
                        }
                    }
                    Ok(result)
                })? {
                    LifecycleResult::ArchiveUpdated {
                        tree_id,
                        session,
                        archived,
                    } => {
                        let reply = self.ok(wire::Answer::ArchiveUpdated { session, archived });
                        if archived {
                            let _ = self.root_account(&tree_id, &cancel).await;
                        }
                        self.sockets.publish_lifecycle(&tree_id).await?;
                        reply?;
                    }
                    _ => {
                        self.refuse(RequestRefusal::UnknownSession)?;
                    }
                }
            }
            Request::Status { attachment } => {
                if let Some(node) = self.attached(attachment, &[])? {
                    let baselines = node.baselines;
                    let status = frames::status(self.request_id()?, attachment, baselines)?;
                    self.send(&status)?;
                }
            }
            Request::Attach { node, retained } => self.attach(node, retained).await?,
            Request::Queue { attachment, edit } => self.edit_queue(attachment, edit).await?,
            Request::Resync { attachment, agent } => self.resync(attachment, agent).await?,
            Request::OpenAgent { attachment, agent } => {
                self.open_agent(attachment, agent).await?;
            }
            Request::Topology { attachment } => {
                let Some(mut node) = self.attached(attachment, &[])?.cloned() else {
                    return Ok(());
                };
                let Some(tree) = self.sockets.host.topology(&node.tree_id).await? else {
                    self.refuse(RequestRefusal::UnknownNode)?;
                    return Ok(());
                };
                if self.ok(wire::Answer::Accepted { duplicate: false })? {
                    let sent = self.send_topology(&mut node, &tree, true);
                    self.connection.node = Some(node);
                    sent?;
                }
            }
            Request::History {
                attachment,
                read,
                agent,
            } => {
                let Some(mut node) = self.attached(attachment, &[])?.cloned() else {
                    return Ok(());
                };
                if let Some(agent) = agent {
                    if node.agent.as_ref().is_none_or(|open| open.id != agent) {
                        self.refuse(RequestRefusal::UnknownNode)?;
                        return Ok(());
                    }
                    node.agent_id = agent;
                }
                let mut request = self.read(&node);
                request.id = Some(self.request_id()?.to_string());
                request.history = Some(read);
                match self.view(&node, &request).await? {
                    Some(view) => {
                        self.send(&view.frames)?;
                    }
                    None => {
                        self.refuse(RequestRefusal::UnknownNode)?;
                    }
                }
            }
            Request::CallDetail {
                attachment,
                session_id,
                call_id,
                agent_id,
            } => {
                let Some(node) = self.root(attachment)? else {
                    return Ok(());
                };
                // Bounded in UTF-16 units, as the browser counts them.
                let long = |id: &str| id.encode_utf16().count() > MAX_CALL_ID;
                if long(&call_id) || agent_id.as_deref().is_some_and(long) {
                    self.malformed_input()?;
                    return Ok(());
                }
                let tree = self
                    .sockets
                    .run(|home| Ok(home.find_session(&session_id)?.map(|(_, tree, _)| tree)))?;
                if tree.as_deref() != Some(node.tree_id.as_str()) {
                    self.refuse(RequestRefusal::UnknownSession)?;
                    return Ok(());
                }
                if !self.ok(wire::Answer::Accepted { duplicate: false })? {
                    return Ok(());
                }
                self.call_detail(&node, session_id, call_id, agent_id)
                    .await?;
            }
            Request::Delete { session } => self.delete(session).await?,
            Request::Compact { attachment } => {
                let Some(node) = self.root(attachment)? else {
                    return Ok(());
                };
                let Some(line) = node.line() else {
                    self.refuse(root_only())?;
                    return Ok(());
                };
                // The operation is fixed by this request, so a retried
                // request names the same single paid compaction.
                let operation = format!("compact:{}", self.operation_id()?);
                let answer = self.sockets.host.compact(line, &operation).await?;
                let answer: Option<Value> =
                    answer.map(|text| serde_json::from_str(&text)).transpose()?;
                let id = self.request_id()?;
                let frame = match answer
                    .as_ref()
                    .and_then(|answer| answer.get("kind")?.as_str())
                {
                    Some("accepted") => frames::ok(id, wire::Answer::Accepted { duplicate: false }),
                    Some("busy" | "in_flight") => {
                        frames::unavailable(id, "compaction waits for an idle session")
                    }
                    Some("nothing") => frames::unavailable(id, "nothing to compact yet"),
                    _ => frames::reply_refused(id),
                };
                self.answer(frame?)?;
            }
            Request::Fork {
                attachment,
                client_id,
                account,
            } => {
                let Some(node) = self.root(attachment)? else {
                    return Ok(());
                };
                self.fork(&node, client_id, account).await?;
            }
        }
        Ok(())
    }

    /// Forks the attached idle `node`: its root line exports its committed
    /// head, and the fork's line admits only a history matching that
    /// export's commitment.
    async fn fork(
        &mut self,
        node: &Attached,
        client_id: wire::ClientDraftId,
        account: Option<String>,
    ) -> Result<()> {
        const BUSY: &str = "fork waits for an idle session";
        let sockets = self.sockets;
        let id = self.request_id()?;
        let Some(source) = sockets.host.fork_source(&node.tree_id).await? else {
            self.answer(frames::unavailable(id, BUSY)?)?;
            return Ok(());
        };
        // The source passes through as the Tree wrote it; only its root
        // line and head are read.
        let source: Value = serde_json::from_str(&source)?;
        let head = SourceHead::deserialize(&source)?;
        let line = format!("line:{}", head.source_line);
        let exported = sockets
            .host
            .export_history(&line, &head.source_head)
            .await?;
        // Only the reply's verdict is read; the document passes through.
        let exported: ExportReply = serde_json::from_str(&exported)?;
        // A line that is not admitted answers with its admission instead.
        if exported.refused.is_none() && exported.export.is_none() {
            return Err(Error::Protocol(
                "a line's export reply is neither an export nor a refusal",
            ));
        }
        if exported.refused.is_some_and(|refused| refused.processes) {
            let detail = "fork waits for the session's background processes to end";
            self.answer(frames::unavailable(id, detail)?)?;
            return Ok(());
        }
        let Some(export) = exported.export else {
            self.answer(frames::unavailable(id, BUSY)?)?;
            return Ok(());
        };
        let request = ForkRequest {
            request_id: client_id.to_string(),
            tree_id: node.tree_id.clone(),
            account: account.filter(|account| !account.is_empty()),
            source,
            history_digest: export.history_digest,
        };
        let identity = self.identity();
        let conn = Some(self.connection.conn.as_str());
        match sockets.fork(conn, &identity, &request).await? {
            SessionCreation::Created { tree_id, .. } => {
                let node_address = wire::NodeAddress {
                    tree_id: tree_id.clone(),
                    agent_id: tree_id.clone(),
                };
                if self.ok(wire::Answer::Moved { node: node_address })? {
                    let moved = frames::moved(node.attachment, tree_id, Some(request.request_id))?;
                    self.send(&[moved])?;
                    self.connection.node = None;
                }
            }
            result => {
                self.answer(frames::creation(id, result, self.connection.extended())?)?;
            }
        }
        Ok(())
    }

    /// Deletes the listed `session` once its tree is quiet. A root prompt
    /// its line has not started, say while a gateway outage holds it, is
    /// withdrawn so the session closes. A turn the line already ended may
    /// not have reached the tree yet: its terminal waits out a failed
    /// delivery's backoff. Either way the line delivers now, briefly.
    async fn delete(&mut self, session: String) -> Result<()> {
        let sockets = self.sockets;
        let host = &sockets.host;
        let tree = sockets.run(|home| Ok(home.find_session(&session)?.map(|(_, tree, _)| tree)))?;
        let Some(tree) = tree else {
            self.refuse(RequestRefusal::UnknownSession)?;
            return Ok(());
        };
        sockets.arm(host.now_ms() + DELETE_WAIT_MS).await?;
        if !sockets.run(|home| home.reserve_delete(&tree, host.now_ms()))? {
            self.refuse(busy(session))?;
            return Ok(());
        }
        sockets.wire.closing.borrow_mut().insert(tree.clone());
        let result = self.close_reserved(session, tree.clone()).await;
        sockets.wire.closing.borrow_mut().remove(&tree);
        result
    }

    async fn close_reserved(&mut self, session: String, tree: String) -> Result<()> {
        let sockets = self.sockets;
        let host = &sockets.host;
        let mut closed = host.close_for_delete(&tree).await?;
        if !closed && let Some(line) = host.root_line(&tree).await? {
            // Flush outstanding facts without changing the queue. Only the
            // Tree's committed Close can discard held follow-ups.
            let end = host.now_ms() + DELETE_WAIT_MS;
            while !closed && host.now_ms() < end {
                if !host.deliver_now(&line).await.unwrap_or(false) {
                    break;
                }
                closed = host.close_for_delete(&tree).await?;
                if !closed {
                    host.sleep(STOP_POLL_MS).await;
                }
            }
        }
        if !closed {
            sockets.run(|home| home.cancel_delete(&tree))?;
            self.refuse(busy(session))?;
            return Ok(());
        }
        let now = host.now_ms();
        match sockets.run(|home| home.delete_session(&session, now))? {
            LifecycleResult::Deleted { tree_id, session } => {
                // Only a committed deletion erases the Tree and its Lines;
                // the session stays deleted if either fails.
                let released = self.release(&tree).is_ok();
                self.ok(wire::Answer::Deleted { session })?;
                sockets.cleanup(&tree_id, released).await?;
            }
            LifecycleResult::Busy => {
                self.refuse(busy(session))?;
            }
            _ => {
                self.refuse(RequestRefusal::UnknownSession)?;
            }
        }
        Ok(())
    }

    /// Sends what `node`'s tree and line hold for one call. Each read that
    /// fails leaves its part empty; the answer then says why nothing was
    /// readable.
    async fn call_detail(
        &mut self,
        node: &Attached,
        session_id: String,
        call_id: String,
        agent_id: Option<String>,
    ) -> Result<()> {
        let host = &self.sockets.host;
        let read = |text: Option<String>| -> Result<Value> {
            Ok(text
                .map(|text| serde_json::from_str(&text))
                .transpose()?
                .unwrap_or(Value::Null))
        };
        let target = host
            .call_target(&node.tree_id, agent_id.as_deref(), &call_id)
            .await;
        let target = read(target.ok().flatten())?;
        let canonical = match (
            target.get("kind").and_then(Value::as_str),
            target.get("line"),
        ) {
            (Some("line"), Some(Value::String(line))) => {
                read(host.call_detail(line, &call_id).await.ok().flatten())?
            }
            _ => Value::Null,
        };
        let answer = serde_json::json!({
            "session_id": session_id, "call_id": call_id, "agent_id": agent_id,
            "target": target, "canonical": canonical,
        });
        let seq = node.seq + 1;
        let frame = frames::call_detail(node.attachment, seq, &answer.to_string())?;
        if self.send(&[frame])?
            && let Some(node) = self.connection.node.as_mut()
        {
            node.seq = seq;
        }
        Ok(())
    }

    /// The connection's node when `attachment` names it; otherwise answers
    /// `not_attached`, discarding the request's `blobs`.
    fn attached(
        &mut self,
        attachment: AttachmentId,
        blobs: &[String],
    ) -> Result<Option<&mut Attached>> {
        if self.connection.node.as_ref().map(|node| node.attachment) != Some(attachment) {
            self.discard(blobs)?;
            self.refuse(RequestRefusal::NotAttached)?;
            return Ok(None);
        }
        Ok(self.connection.node.as_mut())
    }

    /// Stops, or with `release` releases, the listed session `session`,
    /// attached or not.
    async fn named_session(&mut self, session: &str, release: bool) -> Result<()> {
        let Some(tree) = self.session_tree(session)? else {
            self.refuse(RequestRefusal::UnknownSession)?;
            return Ok(());
        };
        let turn = self.sockets.host.root_turn(&tree).await?;
        if release {
            self.release(&tree)?;
            self.ok(match turn {
                None => wire::Answer::Released,
                Some(_) => wire::Answer::Resident {
                    reason: wire::ResidentReason::Work,
                },
            })?;
        } else if let Some(turn) = turn {
            self.stop(&tree, turn, true).await?;
        } else {
            let runner_pending = self.stop_every_process(&tree).await;
            self.ok(wire::Answer::Stopped { runner_pending })?;
        }
        Ok(())
    }

    /// The attached node when `attachment` names it and it is a root;
    /// otherwise answers why not.
    fn root(&mut self, attachment: AttachmentId) -> Result<Option<Attached>> {
        let Some(node) = self.attached(attachment, &[])? else {
            return Ok(None);
        };
        if !node.root() {
            self.refuse(root_only())?;
            return Ok(None);
        }
        Ok(Some(node.clone()))
    }

    /// The tree of the listed session `session`, read only for an admitted
    /// connection.
    fn session_tree(&mut self, session: &str) -> Result<Option<String>> {
        if !self
            .sockets
            .allows(self.connection, self.sockets.host.now_ms())?
        {
            return Ok(None);
        }
        self.sockets
            .run(|home| Ok(home.find_session(session)?.map(|(_, tree, _)| tree)))
    }

    /// Ends this connection's attachment to `tree` and tells the others
    /// attached to it.
    fn release(&mut self, tree: &str) -> Result<()> {
        if let Some(node) = self
            .connection
            .node
            .as_ref()
            .filter(|node| node.tree_id == tree)
        {
            let frame = frames::detached(node.attachment)?;
            self.send(&[frame])?;
            self.connection.node = None;
        }
        self.sockets.release_peers(&self.connection.conn, tree)
    }

    /// Interrupts the attached root's turn; with none running, withdraws
    /// the prompt its line has not started, so the composer stops showing
    /// it as sending.
    async fn interrupt(&mut self, node: Attached) -> Result<()> {
        if let Some(turn) = node.turn {
            return self.stop(&node.tree_id, turn, false).await;
        }
        let withdrawn = match node.line() {
            Some(line) => self
                .sockets
                .host
                .edit_queue(line, &QueueEdit::Withdraw)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        if !self.ok(wire::Answer::Accepted { duplicate: false })? || withdrawn != Some(true) {
            return Ok(());
        }
        let seq = node.seq + 1;
        let frame = frames::prompt_correlation_reset(node.attachment, seq)?;
        if self.send(&[frame])?
            && let Some(node) = self.connection.node.as_mut()
        {
            node.seq = seq;
        }
        Ok(())
    }

    /// Stops `tree`'s root `turn`; a session `stop` also stops its
    /// processes and answers once the turn has ended.
    async fn stop(&mut self, tree: &str, turn: String, stop: bool) -> Result<()> {
        let request = StopSession {
            request_id: self.operation_id()?,
            tree_id: tree.to_owned(),
            turn,
        };
        let identity = self.identity();
        let result = self.sockets.stop_session(&identity, &request).await?;
        let runner_pending = stop && self.stop_every_process(tree).await;
        let accepted = result
            == SessionStop::Settled {
                outcome: ControlReply::Accepted,
            };
        if !(stop && accepted) {
            let frame = frames::control(self.request_id()?, result, stop, None, false)?;
            self.answer(frame)?;
            return Ok(());
        }
        // A Tree receipt proves that it queued the exact interrupt, not that
        // the Line's turn already ended.
        let until = self.sockets.host.now_ms() + STOP_WAIT_MS;
        loop {
            match self.sockets.host.root_turn(tree).await {
                Ok(current) if current.as_deref() != Some(&request.turn) => {
                    self.ok(wire::Answer::Stopped { runner_pending })?;
                    return Ok(());
                }
                Ok(_) => {}
                // Loss of the observation is no proof of a stop.
                Err(_) => break,
            }
            self.sockets.host.sleep(STOP_POLL_MS).await;
            if self.sockets.host.now_ms() >= until {
                break;
            }
        }
        self.unknown_outcome()
    }

    /// A session stop also stops every process of the session, its
    /// subagents' too, running turn or not; an interrupt leaves them. A
    /// session placed on no runner has none, and its lines refuse.
    async fn stop_every_process(&self, tree: &str) -> bool {
        let stop = ProcessStop {
            tree_id: tree.to_owned(),
            agent: None,
            id: None,
            interrupt: false,
        };
        // The turn's stop stands; a process left running stays listed.
        !matches!(self
            .sockets
            .stop_processes(&self.identity(), &stop)
            .await, Ok(kind) if kind == "accepted")
    }

    async fn node_request(
        &mut self,
        kind: NodeRequest,
        node: Attached,
        target: String,
    ) -> Result<()> {
        let request = CloseNode {
            request_id: self.operation_id()?,
            tree_id: node.tree_id,
            caller: node.agent_id,
            target,
        };
        let identity = self.identity();
        let result = self.sockets.node_request(&identity, kind, &request).await?;
        let frame = frames::control(self.request_id()?, result, false, None, false)?;
        self.answer(frame)?;
        Ok(())
    }

    async fn message(
        &mut self,
        client_id: wire::ClientDraftId,
        request: MessageNode,
    ) -> Result<()> {
        use crate::orchestration::protocol::TopologyErrorCode as Code;
        let identity = self.identity();
        let Submitted { duplicate, receipt } =
            self.sockets.message_node(&identity, &request).await?;
        match receipt {
            // The agent can never run again; the detail says why.
            SessionStop::Rejected {
                code:
                    Code::RecipientRecoveryRequired | Code::FollowupClosed | Code::FollowupWorkspaceGone,
                message: detail,
            } => self
                .refuse(RequestRefusal::MailRefused { detail })
                .map(drop),
            receipt => {
                let id = self.request_id()?;
                let frame = frames::control(id, receipt, false, Some(client_id), duplicate)?;
                self.answer(frame)?;
                Ok(())
            }
        }
    }

    /// Why no session can move to `account` now, by the gateway's own list.
    async fn unready(&self, account: &str) -> Result<Option<AccountChoiceRefusal>> {
        let Some(accounts) = self.sockets.option_accounts().await? else {
            return Ok(Some(AccountChoiceRefusal::Failed {
                reason: "the credential gateway did not list its accounts".to_owned(),
            }));
        };
        let reason = match accounts.iter().find(|row| row.account == account) {
            Some(row) if row.ready => return Ok(None),
            Some(_) => "it is not ready",
            None => "the credential gateway does not have it",
        };
        Ok(Some(AccountChoiceRefusal::AccountChoiceInvalid {
            kind: frames::kind_of(account).unwrap_or_default(),
            account: account.to_owned(),
            reason: reason.to_owned(),
        }))
    }

    async fn root_account(&self, tree: &str, request: &RootAccountRequest) -> Result<SessionStop> {
        let id = self.operation_id()?;
        self.sockets
            .root_account(&self.identity(), &id, tree, request)
            .await
    }

    /// A request id is scoped to its connection; this UUID names the
    /// request durably, so a retry on the same connection names the same
    /// operation. Client-supplied creation and draft ids are wider already.
    fn operation_id(&self) -> Result<String> {
        use sha2::Digest as _;
        let digest =
            sha2::Sha256::digest(format!("{}:{}", self.connection.conn, self.request_id()?));
        let hex: String = digest[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        ))
    }

    /// Submits `request` on the attached root, with the images uploaded as
    /// `blobs`; an accepted new draft is also shown as accepted.
    async fn submit(
        &mut self,
        client_id: wire::ClientDraftId,
        mut request: SubmitSession,
        blobs: &[String],
        images: &[ImageMeta],
    ) -> Result<()> {
        let Some(node) = self.connection.node.clone() else {
            return Ok(());
        };
        if node.tree_id != node.agent_id {
            self.discard(blobs)?;
            self.refuse(root_only())?;
            return Ok(());
        }
        request.target_turn_id = match request.mode {
            SubmitMode::Steer => {
                let turn = match node.turn {
                    Some(turn) => Some(turn),
                    None => self.sockets.host.root_turn(&node.tree_id).await?,
                };
                if turn.is_none() {
                    self.discard(blobs)?;
                    let frame = frames::unavailable(
                        self.request_id()?,
                        "steering requires a running turn",
                    )?;
                    self.answer(frame)?;
                    return Ok(());
                }
                turn
            }
            SubmitMode::FollowUp => Some(node.turn.unwrap_or_else(|| "queue".to_owned())),
            SubmitMode::Prompt => None,
        };
        request.tree_id = node.tree_id;
        let mut staged = Vec::with_capacity(images.len());
        if !blobs.is_empty() {
            let conn = &self.connection.conn;
            let taken = self.sockets.run(|home| home.take_uploads(conn, blobs))?;
            let Some(taken) = taken.filter(|taken| taken.len() == images.len()) else {
                self.discard(blobs)?;
                self.malformed_input()?;
                return Ok(());
            };
            for (meta, bytes) in images.iter().zip(taken) {
                staged.push(StagedImageInput {
                    name: meta.name.clone(),
                    media_type: meta.media_type.clone(),
                    bytes,
                });
            }
        }
        let identity = self.identity();
        let Submitted { duplicate, receipt } = self
            .sockets
            .submit_session(&identity, &request, &staged)
            .await?;
        let accepted = receipt
            == SessionStop::Settled {
                outcome: ControlReply::Accepted,
            };
        let frame = frames::control(
            self.request_id()?,
            receipt,
            false,
            Some(client_id),
            duplicate,
        )?;
        if self.answer(frame)? && accepted && !duplicate {
            let Some(node) = self.connection.node.as_mut() else {
                return Ok(());
            };
            let seq = node.seq + 1;
            let frame = frames::draft_accepted(
                node.attachment,
                seq,
                client_id,
                &request.text,
                request.mode,
            )?;
            if self.send(&[frame])?
                && let Some(node) = self.connection.node.as_mut()
            {
                node.seq = seq;
            }
        }
        Ok(())
    }

    /// Drops the uploads `blobs` and tells the client so.
    fn discard(&mut self, blobs: &[String]) -> Result<()> {
        if blobs.is_empty() {
            return Ok(());
        }
        let conn = &self.connection.conn;
        self.sockets.run(|home| home.discard_uploads(conn, blobs))?;
        let frames = blobs
            .iter()
            .map(|id| frames::blob_refused(id.clone(), BlobRefusal::Discarded))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.send(&frames)?;
        Ok(())
    }

    fn identity(&self) -> IngressIdentity {
        IngressIdentity {
            principal: self.connection.principal.clone(),
            exp: self.connection.exp,
        }
    }

    fn watch_frame(&self, watch: &Watch, changed: Option<String>) -> Result<Option<String>> {
        let directory = self.sockets.run(|home| {
            let fields = self.connection.row_fields();
            let rows = home.directory_rows(changed.as_deref(), fields)?;
            if changed.is_some()
                && !rows.iter().any(|row| {
                    row.body
                        .as_ref()
                        .is_some_and(|body| watch.include_archived || body["archived"] != true)
                })
            {
                home.directory_rows(None, fields)
            } else {
                Ok(rows)
            }
        })?;
        match frames::watch(
            self.connection.shown(directory),
            &DirectoryWatch {
                attachment: watch.attachment,
                seq: watch.seq + 1,
                include_archived: watch.include_archived,
                changed,
            },
        ) {
            Ok(frame) => Ok(Some(frame)),
            Err(WireError::TooLarge) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn publish_watch(&mut self, changed: Option<String>) -> Result<()> {
        let Some(watch) = self.connection.watch.as_ref() else {
            return Ok(());
        };
        // A refresh can require a full replacement after the directory grows.
        // End only this attachment rather than sending a partial directory.
        let Some(frame) = self.watch_frame(watch, changed)? else {
            self.send(&[frames::detached(watch.attachment)?])?;
            self.connection.watch = None;
            return Ok(());
        };
        if self.send(&[frame])?
            && let Some(watch) = self.connection.watch.as_mut()
        {
            watch.seq += 1;
        }
        Ok(())
    }

    fn send(&mut self, frames: &[String]) -> Result<bool> {
        self.sockets.send(self.socket, self.connection, frames)
    }

    fn ok(&mut self, answer: wire::Answer) -> Result<bool> {
        let frame = frames::ok(self.request_id()?, answer)?;
        self.answer(frame)
    }

    fn refuse(&mut self, reason: RequestRefusal) -> Result<bool> {
        let frame = frames::refused(self.request_id()?, reason)?;
        self.answer(frame)
    }

    fn unknown_outcome(&mut self) -> Result<()> {
        let frame = frames::unknown_outcome(self.request_id()?)?;
        self.answer(frame)?;
        Ok(())
    }

    fn refused(&mut self) -> Result<()> {
        let frame = frames::reply_refused(self.request_id()?)?;
        self.answer(frame)?;
        Ok(())
    }

    fn malformed_input(&mut self) -> Result<()> {
        let frame = frames::malformed_input(self.request_id()?)?;
        self.answer(frame)?;
        Ok(())
    }

    fn answer(&mut self, frame: String) -> Result<bool> {
        let sent = self.send(&[frame])?;
        self.answered = sent;
        Ok(sent)
    }

    fn request_id(&self) -> Result<RequestId> {
        self.id.ok_or(Error::Protocol("request has no id"))
    }
}

/// How long a delete waits for its root line to settle.
const DELETE_WAIT_MS: i64 = 5_000;

/// How long a session stop waits for its turn to end, and how often it looks.
const STOP_WAIT_MS: i64 = 2_000;
const STOP_POLL_MS: u32 = 100;
/// When Home sends a request again whose call did not return.
const CANCEL_RETRY_MS: i64 = 2_000;

/// The longest call or agent id a call-detail or open-agent request may
/// name, in UTF-16 units.
const MAX_CALL_ID: usize = 128;

/// Where a fork source's history is.
#[derive(Deserialize)]
struct SourceHead {
    source_line: String,
    source_head: String,
}

/// The verdict of a line's export reply; the rest passes through unread.
#[derive(Deserialize)]
struct ExportReply {
    #[serde(default)]
    refused: Option<ExportRefusal>,
    #[serde(default)]
    export: Option<ExportedHead>,
}

#[derive(Deserialize)]
struct ExportRefusal {
    #[serde(default)]
    processes: bool,
}

#[derive(Deserialize)]
struct ExportedHead {
    history_digest: String,
}

/// The refusal of a session the operator may not end while it is busy.
fn busy(session: String) -> RequestRefusal {
    RequestRefusal::SessionLifecycleRefused {
        session,
        reason: wire::LifecycleReason::Busy {
            turn: true,
            children: Vec::new(),
            children_truncated: false,
            processes: Vec::new(),
            processes_truncated: false,
            state_unknown: false,
        },
    }
}

/// The refusal of an intent only a root attachment may send.
fn root_only() -> RequestRefusal {
    RequestRefusal::Unsupported {
        detail: "intent requires a root attachment".into(),
    }
}

impl From<WireError> for Error {
    fn from(error: WireError) -> Self {
        Self::Operation(Box::new(error))
    }
}
#[cfg(test)]
mod tests;
