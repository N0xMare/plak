//! The hosted Home's protocol 14 connections: each admitted request is
//! routed here and answered with the frames `wire` encodes. The host
//! supplies the platform's sockets, clock and storage through [`HomeHost`].

mod uploads;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use plakd_wire_types::v14::BlobRefusal;
use plakd_wire_types::wire::{self, AttachmentId, RequestId, RequestRefusal, WireError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::lifecycle::LifecycleResult;
use super::wire::{self as frames, DirectoryWatch, GatewayAccount, ImageMeta, Request, Step};
use super::{
    Home, HomeTransaction, IngressIdentity, SessionStop, StagedImageInput, SubmitMode,
    SubmitSession,
};
use crate::hosted::cloud::line::actor::LocalFuture;
use crate::hosted::cloud::sql::Database;
use crate::hosted::cloud::{Error, Result};

/// The most bytes one send, or a socket's buffer, may hold.
const MAX_OUTPUT: u64 = 2 * 1024 * 1024;
/// The bytes a socket may be sent per second, averaged.
const MAX_OUTPUT_RATE: u64 = 4 * MAX_OUTPUT;
/// Admitted identities kept between settings changes.
const MAX_ADMITTED: usize = 64;

/// What a host platform supplies to the Home's connections.
pub trait HomeHost {
    /// The object's SQL database.
    type Database: Database;
    /// One accepted socket.
    type Socket;

    /// The object's database.
    fn database(&self) -> &Self::Database;

    /// Wall time in Unix milliseconds.
    fn now_ms(&self) -> i64;

    /// The connection saved on `socket`, or none when it has none.
    fn attachment(&self, socket: &Self::Socket) -> Option<Connection>;

    /// Saves `connection` on `socket`, so it outlives hibernation.
    fn save(&self, socket: &Self::Socket, connection: &Connection);

    /// The bytes `socket` has buffered, or none when it is not open.
    fn buffered(&self, socket: &Self::Socket) -> Option<u64>;

    /// Sends `frames` on an open `socket`, in order.
    fn send(&self, socket: &Self::Socket, frames: &[String]);

    /// Closes `socket` with `code` and `reason`.
    fn close(&self, socket: &Self::Socket, code: u16, reason: &str);

    /// The turn `tree`'s root runs, if any.
    fn root_turn<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>>;
}

/// Work the Home binding still does itself. Each operation goes once its
/// logic moves into this crate; a host that is not Cloudflare supplies
/// them only until then.
pub trait HomeBinding {
    /// Sends the directory change of `tree` to the connections that watch
    /// the directory or show `tree`.
    fn directory_changed(&self, tree: &str);

    /// Each paired runner's known presence, by name; unknown is left out.
    fn runner_presence(&self) -> LocalFuture<'_, Result<BTreeMap<String, bool>>>;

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
}

/// A submission's receipt.
#[derive(Deserialize)]
pub struct Submitted {
    /// Whether this request id was already reserved.
    #[serde(default)]
    pub duplicate: bool,
    /// The receipt.
    #[serde(flatten)]
    pub receipt: SessionStop,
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
    /// State the binding still keeps for itself.
    #[serde(flatten)]
    pub rest: Map<String, Value>,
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
    /// State the binding still keeps for itself.
    #[serde(flatten)]
    pub rest: Map<String, Value>,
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
pub struct HomeSockets<H> {
    home: Rc<Home>,
    host: H,
    binary: String,
    /// Identities the current settings admit, by principal and expiry.
    admitted: RefCell<HashSet<(String, i64)>>,
}

impl<H: HomeHost + HomeBinding> HomeSockets<H> {
    /// Serves `home` over `host`; `binary` is the build's binary id.
    pub fn new(home: Rc<Home>, host: H, binary: String) -> Self {
        Self {
            home,
            host,
            binary,
            admitted: RefCell::new(HashSet::new()),
        }
    }

    /// The host.
    pub const fn host(&self) -> &H {
        &self.host
    }

    /// Forgets admissions after a committed settings write.
    pub fn settings_changed(&self) {
        self.admitted.borrow_mut().clear();
    }

    /// Routes one admitted text message from `socket`; `hello` when the
    /// connection has not been welcomed. Answers false for a request the
    /// binding still routes itself.
    ///
    /// # Errors
    /// Fails, after any answer, when a request without an id fails.
    pub async fn route(&self, socket: &H::Socket, line: &str, hello: bool) -> Result<bool> {
        let Some(mut connection) = self.host.attachment(socket) else {
            return Ok(true);
        };
        if hello {
            self.hello(socket, &mut connection, line)?;
            self.host.save(socket, &connection);
            return Ok(true);
        }
        let (id, step) = frames::request(line)?;
        let Step::Here(request) = step else {
            return Ok(false);
        };
        let mut exchange = Exchange {
            sockets: self,
            socket,
            connection: &mut connection,
            id,
            answered: false,
        };
        let result = exchange.serve(request).await;
        let answered = exchange.answered;
        let outcome = match (result, id) {
            (Ok(()), _) => Ok(true),
            (Err(error), None) => Err(error),
            // A connection that lost its answer rereads or recovers on reconnect.
            (Err(_), Some(id)) => {
                if !answered {
                    let refused = frames::reply_refused(id)?;
                    self.send(socket, &mut connection, &[refused])?;
                }
                Ok(true)
            }
        };
        self.host.save(socket, &connection);
        outcome
    }

    /// Drops what a closed `socket` was uploading.
    ///
    /// # Errors
    /// Fails when the uploads cannot be dropped.
    pub fn closed(&self, socket: &H::Socket) -> Result<()> {
        let Some(connection) = self.host.attachment(socket) else {
            return Ok(());
        };
        self.run(|home| home.forget_uploads(&connection.conn))
    }

    /// Drops uploads left behind past their expiry.
    ///
    /// # Errors
    /// Fails when they cannot be dropped.
    pub fn sweep(&self) -> Result<()> {
        let now = self.host.now_ms();
        self.run(|home| home.sweep_uploads(now))
    }

    /// Closes a connection whose `hello` did not arrive in time.
    ///
    /// # Errors
    /// Fails when the refusal cannot be encoded or admission cannot be read.
    pub fn hello_timeout(&self, socket: &H::Socket) -> Result<()> {
        let Some(mut connection) = self.host.attachment(socket) else {
            return Ok(());
        };
        self.hello(socket, &mut connection, "")?;
        self.host.save(socket, &connection);
        Ok(())
    }

    fn hello(&self, socket: &H::Socket, connection: &mut Connection, line: &str) -> Result<()> {
        match frames::hello(&self.home, line, &self.binary)? {
            Ok(welcome) => {
                if self.send(socket, connection, &[welcome])? {
                    connection.generation = Some(self.home.generation().to_string());
                    connection.hello_by = None;
                }
            }
            Err(refused) => {
                if self.send(socket, connection, &[refused])? {
                    self.host.close(socket, 1008, "");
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
        let Some(buffered) = self.host.buffered(socket) else {
            return Ok(false);
        };
        let now = self.host.now_ms();
        if !self.allows(connection, now)? {
            self.host.close(socket, 1008, "access revoked");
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
            self.host.close(socket, 1008, "output queue full");
            return Ok(false);
        }
        self.host.send(socket, frames);
        Ok(true)
    }

    // Within one settings revision an admitted identity stays admitted
    // until its assertion expires, so only a miss reads SQLite.
    fn allows(&self, connection: &Connection, now: i64) -> Result<bool> {
        let key = (connection.principal.clone(), connection.exp);
        if now < connection.exp.saturating_mul(1000) && self.admitted.borrow().contains(&key) {
            return Ok(true);
        }
        let identity = IngressIdentity {
            principal: connection.principal.clone(),
            exp: connection.exp,
        };
        let allowed = self.run(|home| home.allows(&identity, now))?;
        if allowed {
            let mut admitted = self.admitted.borrow_mut();
            if admitted.len() >= MAX_ADMITTED {
                admitted.clear();
            }
            admitted.insert(key);
        }
        Ok(allowed)
    }

    fn run<T>(
        &self,
        operation: impl FnOnce(HomeTransaction<'_, <H::Database as Database>::Tx<'_>>) -> Result<T>,
    ) -> Result<T> {
        self.host
            .database()
            .transaction(|tx| operation(self.home.bind(tx)?))
    }
}

/// One request being answered on one connection.
struct Exchange<'a, 'c, H: HomeHost + HomeBinding> {
    sockets: &'a HomeSockets<H>,
    socket: &'a H::Socket,
    connection: &'c mut Connection,
    id: Option<RequestId>,
    answered: bool,
}

impl<H: HomeHost + HomeBinding> Exchange<'_, '_, H> {
    async fn serve(&mut self, request: Request) -> Result<()> {
        match request {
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
                // Hosted operator mail reaches the root as a root submission:
                // urgent steers its running turn, otherwise it queues a
                // follow-up or starts a turn when idle. Child mail has no
                // hosted delivery path, so it is refused before any write.
                let Some(node) = self.attached(attachment, &[])? else {
                    return Ok(());
                };
                if node.tree_id != node.agent_id {
                    self.refuse(root_only())?;
                } else if target != node.tree_id {
                    self.refuse(RequestRefusal::MailRefused {
                        detail: "hosted operator mail reaches only the root".to_owned(),
                    })?;
                } else if let Some(client_id) = client_id {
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
                    };
                    self.submit(client_id, request, &[], &[]).await?;
                } else {
                    self.malformed_input()?;
                }
            }
            Request::Close { text, code } => {
                if self.send(&[text])? {
                    self.sockets.host.close(self.socket, code, "");
                }
            }
            Request::Watch { include_archived } => {
                if self.connection.watch.is_some() {
                    self.refuse(RequestRefusal::OneInFlight)?;
                    return Ok(());
                }
                let attachment = self.connection.next;
                self.connection.next += 1;
                self.connection.watch = Some(Watch {
                    attachment,
                    seq: 0,
                    include_archived,
                });
                if self.ok(wire::Answer::Watching { attachment })? {
                    self.publish_watch(None)?;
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
                    node.rest.insert("agent".to_owned(), Value::Null);
                    self.ok(wire::Answer::Accepted { duplicate: false })?;
                }
            }
            Request::List(read) => {
                let directory = self.sockets.run(|home| home.directory())?;
                let frame = frames::list(self.request_id()?, directory, &read)?;
                self.send(&[frame])?;
            }
            Request::Options { workspace } => {
                let binding = &self.sockets.host;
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
                        self.sockets.host.directory_changed(&tree_id);
                        self.ok(wire::Answer::Renamed { session, title })?;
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
                match self
                    .sockets
                    .run(|home| home.archive_session(&session, archived, now))?
                {
                    LifecycleResult::ArchiveUpdated {
                        tree_id,
                        session,
                        archived,
                    } => {
                        self.sockets.host.directory_changed(&tree_id);
                        self.ok(wire::Answer::ArchiveUpdated { session, archived })?;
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
                    self.refused()?;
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
            .host
            .submit_session(&identity, &request, &staged)
            .await?;
        let accepted = receipt
            == SessionStop::Settled {
                outcome: crate::hosted::cloud::tree::ControlReply::Accepted,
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

    fn publish_watch(&mut self, changed: Option<String>) -> Result<()> {
        let Some(watch) = self.connection.watch.clone() else {
            return Ok(());
        };
        let directory = self.sockets.run(|home| home.directory())?;
        let frame = frames::watch(
            directory,
            &DirectoryWatch {
                attachment: watch.attachment,
                seq: watch.seq + 1,
                include_archived: watch.include_archived,
                changed,
            },
        )?;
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
