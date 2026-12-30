//! A connection's intake: the upgrade tickets that admit a socket, the
//! messages it queues, and the drain that answers them in order and keeps
//! the connection current between them. A connection's queue lives in
//! memory, so hibernation drops only messages not yet read.

use std::collections::{HashSet, VecDeque};

use futures_util::future::join_all;
use plakd_wire_types::wire::RequestId;
use serde_json::{Map, Value};

use super::super::wire::{self as frames, Request};
use super::super::{HomeTransaction, IngressIdentity};
use super::{Changed, Connection, HomeBinding, HomeHost, HomeSockets, Inbound, Noted};
use crate::hosted::cloud::Result;
use crate::hosted::cloud::sql::Bind::{I64, Text};
use crate::hosted::cloud::sql::{Sql, sql_i64};
use crate::hosted::sessions::digest_parts;

/// How long a ticket waits for its upgrade, and a socket for its `hello`.
const HELLO_MS: i64 = 10_000;
// Cleanup runs immediately at commit. A peer that cannot accept it yet
// (for example during an upgrade) should not wake Home every second.
const LIFECYCLE_RETRY_MS: i64 = 30_000;
const MAX_CONNECTIONS: usize = 64;
const MAX_TICKETS: i64 = 64;
/// Messages one connection may queue, and their bytes.
const MAX_QUEUED: usize = 16;
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
/// Ranges of seen request ids a connection keeps.
const MAX_ID_RANGES: usize = 9;
/// The longest principal, as JSON text, a ticket admits.
const MAX_PRINCIPAL_JSON: usize = 322;
/// Requests a connection may send at once, and how many refill each
/// millisecond.
const RATE_BURST: f64 = 60.0;
const RATE_REFILL: f64 = 0.02;

/// What a ticket request is answered.
#[derive(Debug, PartialEq, Eq)]
pub enum Opened {
    /// The identity is not admitted.
    Refused,
    /// Too many tickets wait for their upgrade.
    RetryLater,
    /// The ticket the upgrade presents.
    Upgrade(String),
}

/// What an upgrade request is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upgrade {
    /// The socket was accepted.
    Accepted,
    /// The request or its ticket is not an admitted upgrade.
    Forbidden,
    /// The identity lost admission, or too many sockets are open.
    Unavailable,
}

impl Upgrade {
    /// The HTTP status that answers the upgrade.
    #[must_use]
    pub const fn status(self) -> u16 {
        match self {
            Self::Accepted => 101,
            Self::Forbidden => 403,
            Self::Unavailable => 503,
        }
    }
}

/// What changed in a tree Home shows its clients.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    /// Its commits or topology, and its directory entry.
    Committed,
    /// A line's live text or waits.
    Live,
    /// Its root line's queue.
    Queue,
    /// Its root line's queue, which Home held no other of: it may be late.
    QueueUnsure,
    /// What its agents do.
    Activity,
}

/// One connection's pending messages and noted changes.
#[derive(Default)]
pub(super) struct Work {
    messages: VecDeque<Queued>,
    /// Ids of queued requests, while they wait.
    ids: HashSet<RequestId>,
    bytes: usize,
    /// The changes noted; a release is noted in `releases` instead.
    noted: Noted,
    releases: HashSet<String>,
    running: bool,
}

impl Work {
    /// Notes `change` to `tree` for a connection `attached` to it, and a
    /// commit in the directory it is `watching`.
    fn note(&mut self, change: Change, tree: &str, attached: bool, watching: bool) {
        // The request in flight may itself be attaching this tree.
        if attached || self.running {
            match change {
                Change::Committed => self.noted.committed = true,
                Change::Live => self.noted.live = true,
                Change::Queue => self.noted.queue = true,
                Change::QueueUnsure => {
                    self.noted.queue = true;
                    self.noted.queue_unsure = true;
                }
                Change::Activity => self.noted.activity = true,
            }
        }
        if change == Change::Committed && (watching || self.running) {
            self.noted.changed = Some(match self.noted.changed.take() {
                None => Changed::Tree(tree.to_owned()),
                Some(Changed::Tree(held)) if held == tree => Changed::Tree(held),
                Some(_) => Changed::Many,
            });
        }
    }

    fn idle(&self) -> bool {
        self.messages.is_empty() && self.noted == Noted::default() && self.releases.is_empty()
    }
}

/// One message waiting on its connection.
struct Queued {
    line: String,
    /// The request, when the connection was welcomed as it arrived.
    request: Option<(Option<RequestId>, Request)>,
    bytes: usize,
    duplicate: bool,
}

impl<H: HomeHost> HomeSockets<H>
where
    Self: HomeBinding,
{
    /// Issues an upgrade ticket to the verified `identity` (JSON).
    ///
    /// # Errors
    /// Fails when `identity` is not a verified identity or SQLite fails.
    pub fn open(&self, identity: &str) -> Result<Opened> {
        let value: Value = serde_json::from_str(identity)?;
        let Some(principal) = value.get("principal").and_then(Value::as_str) else {
            return Ok(Opened::Refused);
        };
        if serde_json::to_string(principal)?.len() > MAX_PRINCIPAL_JSON {
            return Ok(Opened::Refused);
        }
        let identity: IngressIdentity = serde_json::from_value(value)?;
        let now = self.host.now_ms();
        if !self.admits(&identity.principal, identity.exp, now)? {
            return Ok(Opened::Refused);
        }
        // Tickets are in SQLite so the upgrade finds one across hibernation.
        let ticket = self.host.random_id();
        let verified = serde_json::to_string(&identity)?;
        let issued = self.run(|home| home.issue_ticket(&ticket, &verified, now))?;
        Ok(if issued {
            Opened::Upgrade(ticket)
        } else {
            Opened::RetryLater
        })
    }

    /// Accepts the WebSocket upgrade of `path` with `method` and its
    /// `upgrade` header when it presents a live ticket, spending the ticket
    /// either way.
    ///
    /// # Errors
    /// Fails when SQLite, the alarm or the platform fails.
    pub async fn upgrade(
        &self,
        path: &str,
        method: &str,
        upgrade: Option<&str>,
    ) -> Result<Upgrade> {
        let ticket = path.get("/wire/".len()..).unwrap_or_default();
        let entry = self.run(|home| home.take_ticket(ticket))?;
        let now = self.host.now_ms();
        let Some((verified, until)) = entry else {
            return Ok(Upgrade::Forbidden);
        };
        let identity: IngressIdentity = serde_json::from_str(&verified)?;
        if !path.starts_with("/wire/")
            || method != "GET"
            || !upgrade.is_some_and(|upgrade| upgrade.eq_ignore_ascii_case("websocket"))
            || until <= now
            || !self.admits(&identity.principal, identity.exp, now)?
        {
            return Ok(Upgrade::Forbidden);
        }
        let hello_by = now + HELLO_MS;
        self.arm(hello_by.min(identity.exp.saturating_mul(1000)))
            .await?;
        if !self.admits(&identity.principal, identity.exp, self.host.now_ms())?
            || self.host.sockets()?.len() >= MAX_CONNECTIONS
        {
            return Ok(Upgrade::Unavailable);
        }
        let socket = self.host.accept(&principal_tag(&identity.principal))?;
        let connection = Connection {
            conn: self.host.random_id(),
            principal: identity.principal,
            exp: identity.exp,
            generation: None,
            hello_by: Some(hello_by),
            next: 1,
            node: None,
            watch: None,
            output_bytes: 0.0,
            output_at: now,
            checked: Some(self.home.generation().to_string()),
            retry: None,
            ids: Vec::new(),
            rate: RATE_BURST,
            rate_at: now,
            caps: Vec::new(),
            rest: Map::new(),
        };
        self.save(&socket, &connection)?;
        Ok(Upgrade::Accepted)
    }

    /// Queues one message from `socket`, `text` unless it was binary, and
    /// answers the queue in order. A socket this cannot serve is closed.
    pub async fn message(&self, socket: &H::Socket, text: Option<String>) {
        if self.enqueue(socket, text).await.is_err() {
            self.failed(socket);
        }
    }

    /// Notes that `tree`'s commits or topology, and its directory entry,
    /// changed, and refreshes the welcomed sockets.
    ///
    /// # Errors
    /// Fails when the sockets cannot be listed.
    pub fn tree_changed(&self, tree: &str) -> Result<()> {
        self.notice(tree, Change::Committed)
    }

    pub(super) async fn publish_lifecycle(&self, tree: &str) -> Result<()> {
        if self.tree_changed(tree).is_ok() {
            self.run(|home| home.published(tree))?;
        } else {
            self.arm(self.host.now_ms() + LIFECYCLE_RETRY_MS).await?;
        }
        Ok(())
    }

    pub(super) async fn cleanup(&self, tree: &str, released: bool) -> Result<()> {
        let forgotten = matches!(self.host.forget(tree).await, Ok(Some(reply))
        if serde_json::from_str::<Value>(&reply).is_ok_and(|value| {
            matches!(value["kind"].as_str(), Some("forgetting" | "forgotten"))
        }));
        let dropped = self.release_import(tree).await.is_ok();
        if self.tree_changed(tree).is_ok() && released && forgotten && dropped {
            self.run(|home| home.finish_cleanup(tree))?;
        }
        Ok(())
    }

    /// Answers the sockets whose `retry` is due.
    ///
    /// # Errors
    /// Fails when the sockets cannot be listed.
    pub async fn retry(&self) -> Result<()> {
        let now = self.host.now_ms();
        for (tree, session, deleting) in self.run(|home| home.lifecycle_work())? {
            if !deleting {
                if self.tree_changed(&tree).is_ok() {
                    self.run(|home| home.published(&tree))?;
                }
                continue;
            }
            if self.wire.closing.borrow().contains(&tree) {
                continue;
            }
            if let Some(session) = session {
                match self.host.close_for_delete(&tree).await {
                    Ok(true) => {
                        self.run(|home| home.delete_session(&session, now))?;
                    }
                    Ok(false) => {
                        self.run(|home| home.cancel_delete(&tree))?;
                        continue;
                    }
                    Err(_) => continue,
                }
            }
            if self.run(|home| home.tombstoned(&format!("tree:{tree}")))? {
                self.cleanup(&tree, self.release_peers("", &tree).is_ok())
                    .await?;
            }
        }
        let mut due = Vec::new();
        for socket in self.host.sockets()? {
            let Some(connection) = self
                .open_connection(&socket)
                .filter(|connection| connection.retry.is_some_and(|retry| retry <= now))
            else {
                continue;
            };
            if self.claim(&connection.conn, |_| {}) {
                due.push((socket, connection));
            }
        }
        join_all(due.into_iter().map(|(socket, connection)| async move {
            self.drain(&socket, connection).await;
        }))
        .await;
        Ok(())
    }

    /// Drops lapsed tickets and uploads, and closes sockets past their
    /// assertion's expiry or their `hello` deadline.
    ///
    /// # Errors
    /// Fails when the rows cannot be dropped or the sockets listed.
    pub fn sweep(&self) -> Result<()> {
        let now = self.host.now_ms();
        self.run(|home| {
            home.sweep_tickets(now)?;
            home.sweep_uploads(now)
        })?;
        for socket in self.host.sockets()? {
            if !matches!(self.host.buffered(&socket), Ok(Some(_))) {
                continue;
            }
            let swept = match self.connection(&socket) {
                Ok(Some(connection)) if now < connection.exp.saturating_mul(1000) => {
                    if connection.hello_by.is_some_and(|by| by <= now) {
                        self.hello_timeout(&socket, connection)
                    } else {
                        Ok(())
                    }
                }
                Ok(_) => self.host.close(&socket, 1008, "access revoked"),
                Err(error) => Err(error),
            };
            if swept.is_err() {
                self.failed(&socket);
            }
        }
        Ok(())
    }

    /// When the object's alarm must next run, or none, with the earliest
    /// socket expiry scheduled.
    ///
    /// # Errors
    /// Fails when the sockets cannot be listed or the expiry scheduled.
    pub fn socket_alarm(&self) -> Result<Option<i64>> {
        let mut expiry: Option<i64> = None;
        let mut deadline = (!self.run(|home| home.lifecycle_work())?.is_empty())
            .then(|| self.host.now_ms() + LIFECYCLE_RETRY_MS);
        for socket in self.host.sockets()? {
            let Some(connection) = self.open_connection(&socket) else {
                continue;
            };
            let at = connection.exp.saturating_mul(1000);
            expiry = Some(expiry.map_or(at, |expiry| expiry.min(at)));
            let next = [connection.hello_by, connection.retry]
                .into_iter()
                .flatten()
                .min();
            if let Some(next) = next {
                deadline = Some(deadline.map_or(next, |deadline| deadline.min(next)));
            }
        }
        let due = self.run(|home| home.schedule_socket_expiry(expiry))?;
        Ok(match deadline {
            None => due,
            Some(deadline) => Some(due.unwrap_or(deadline).min(deadline)),
        })
    }

    /// Notes `change` to `tree` on each welcomed socket and starts the
    /// drain of each that is idle; one may wake to more than the change.
    pub(super) fn notice(&self, tree: &str, change: Change) -> Result<()> {
        self.notice_to(None, tree, change)
    }

    /// As [`Self::notice`], on the socket of connection `conn` alone if one
    /// is named.
    pub(super) fn notice_to(&self, conn: Option<&str>, tree: &str, change: Change) -> Result<()> {
        let mut drains = Vec::new();
        for socket in self.host.sockets()? {
            let Some(connection) = self
                .open_connection(&socket)
                .filter(|connection| connection.generation.is_some())
                .filter(|connection| conn.is_none_or(|conn| connection.conn == conn))
            else {
                continue;
            };
            let attached = connection
                .node
                .as_ref()
                .is_some_and(|node| node.tree_id == tree);
            let watching = connection.watch.is_some();
            // An idle one that shows nothing of the tree has nothing to do.
            let concerns = attached || watching && change == Change::Committed;
            if !concerns && !self.running(&connection.conn) {
                continue;
            }
            if self.claim(&connection.conn, |work| {
                work.note(change, tree, attached, watching);
            }) {
                drains.push((socket, connection));
            }
        }
        self.start(drains);
        Ok(())
    }

    /// Sends the sockets that asked for projects their directory again: any
    /// row may name another project now.
    pub(in super::super) fn projects_changed(&self) -> Result<()> {
        let mut drains = Vec::new();
        for socket in self.host.sockets()? {
            let Some(connection) = self.open_connection(&socket).filter(|connection| {
                connection.generation.is_some() && connection.row_fields().projects
            }) else {
                continue;
            };
            if self.claim(&connection.conn, |work| {
                if connection.watch.is_some() || work.running {
                    work.noted.changed = Some(Changed::Many);
                }
            }) {
                drains.push((socket, connection));
            }
        }
        self.start(drains);
        Ok(())
    }

    /// Tells the sockets that asked for it that somebody signed in to the
    /// provider `account`, or may have when it is not `known`.
    pub(in super::super) fn signed_in(&self, account: &str, known: bool) -> Result<()> {
        let mut drains = Vec::new();
        for socket in self.host.sockets()? {
            let Some(connection) = self.open_connection(&socket).filter(|connection| {
                connection.generation.is_some() && connection.takes_sign_ins()
            }) else {
                continue;
            };
            if self.claim(&connection.conn, |work| {
                work.noted.sign_ins.push((account.to_owned(), known));
            }) {
                drains.push((socket, connection));
            }
        }
        self.start(drains);
        Ok(())
    }

    /// Detaches the other sockets attached to `tree` after `conn` released it.
    pub(super) fn release_peers(&self, conn: &str, tree: &str) -> Result<()> {
        let mut drains = Vec::new();
        for peer in self.host.sockets()? {
            let Ok(Some(connection)) = self.connection(&peer) else {
                continue;
            };
            if connection.conn == conn
                || connection
                    .node
                    .as_ref()
                    .is_none_or(|node| node.tree_id != tree)
            {
                continue;
            }
            if self.claim(&connection.conn, |work| {
                work.releases.insert(tree.to_owned());
            }) {
                drains.push((peer, connection));
            }
        }
        self.start(drains);
        Ok(())
    }

    async fn enqueue(&self, socket: &H::Socket, text: Option<String>) -> Result<()> {
        let now = self.host.now_ms();
        let Some(connection) = self
            .connection(socket)?
            .filter(|connection| now < connection.exp.saturating_mul(1000))
        else {
            return self.host.close(socket, 1008, "access revoked");
        };
        let Some(line) = text else {
            return self.host.close(socket, 1003, "text messages only");
        };
        let bytes = line.len();
        let full = self
            .wire
            .work
            .borrow()
            .get(&connection.conn)
            .is_some_and(|work| {
                work.messages.len() >= MAX_QUEUED || work.bytes + bytes > MAX_MESSAGE
            });
        if full || bytes > MAX_MESSAGE {
            return self.host.close(socket, 1008, "input queue full");
        }
        // A welcomed connection's request is read now, for its id.
        let request = match connection.generation {
            Some(_) => match frames::request(&line) {
                Ok(request) => Some(request),
                Err(_) => return self.host.close(socket, 1008, "bad wire frame"),
            },
            None => None,
        };
        let id = request.as_ref().and_then(|(id, _)| *id);
        let start = self.claim(&connection.conn, |work| {
            let duplicate = id.is_some_and(|id| !work.ids.insert(id));
            work.messages.push_back(Queued {
                line,
                request,
                bytes,
                duplicate,
            });
            work.bytes += bytes;
        });
        if start {
            self.drain(socket, connection).await;
        }
        Ok(())
    }

    /// Changes the work of `conn` with `change`; answers whether its drain
    /// should start, marking it started.
    fn claim(&self, conn: &str, change: impl FnOnce(&mut Work)) -> bool {
        let mut works = self.wire.work.borrow_mut();
        let work = works.entry(conn.to_owned()).or_default();
        change(work);
        !std::mem::replace(&mut work.running, true)
    }

    /// Whether a drain of connection `conn` runs.
    fn running(&self, conn: &str) -> bool {
        let works = self.wire.work.borrow();
        works.get(conn).is_some_and(|work| work.running)
    }

    /// Spawns the claimed `drains`.
    fn start(&self, drains: Vec<(H::Socket, Connection)>) {
        if drains.is_empty() {
            return;
        }
        let Some(sockets) = self.this.upgrade() else {
            return;
        };
        self.host.spawn(Box::pin(async move {
            let sockets = &sockets;
            join_all(drains.into_iter().map(|(socket, connection)| async move {
                sockets.drain(&socket, connection).await;
            }))
            .await;
        }));
    }

    /// Answers a claimed connection's queue and changes until none are
    /// left, from `connection` as saved; a failure closes the socket. Only
    /// the drain saves a welcomed connection, so it keeps it between steps.
    async fn drain(&self, socket: &H::Socket, connection: Connection) {
        let conn = connection.conn.clone();
        let drained = self.drain_work(socket, &conn, connection).await;
        self.wire.work.borrow_mut().remove(&conn);
        // One that closed while its creation waited was forgotten before.
        if !matches!(self.host.buffered(socket), Ok(Some(_))) {
            self.wire.overdue.borrow_mut().remove(&conn);
        }
        if drained.is_err() {
            self.failed(socket);
        }
    }

    async fn drain_work(
        &self,
        socket: &H::Socket,
        conn: &str,
        mut connection: Connection,
    ) -> Result<()> {
        while self.host.buffered(socket)?.is_some() {
            let now = self.host.now_ms();
            if !self.allows(&connection, now)? {
                return self.host.close(socket, 1008, "access revoked");
            }
            if connection.hello_by.is_some_and(|by| by <= now) {
                return self.hello_timeout(socket, connection);
            }
            let queued = self.with_work(conn, |work| work.messages.pop_front());
            if let Some(queued) = queued.flatten() {
                let (id, bytes, duplicate) = (
                    queued.request.as_ref().and_then(|(id, _)| *id),
                    queued.bytes,
                    queued.duplicate,
                );
                self.take(socket, &mut connection, queued).await?;
                self.with_work(conn, |work| {
                    if !duplicate && let Some(id) = id {
                        work.ids.remove(&id);
                    }
                    work.bytes -= bytes;
                });
                continue;
            }
            let released = connection.node.as_ref().map(|node| node.tree_id.clone());
            let noted = self.with_work(conn, |work| {
                let released = released.is_some_and(|tree| work.releases.contains(&tree));
                work.releases.clear();
                Noted {
                    released,
                    ..std::mem::take(&mut work.noted)
                }
            });
            let Some(noted) = noted else {
                return Ok(());
            };
            let worked = self.refresh(socket, &mut connection, noted).await?;
            // Work that arrived while the refresh waited is not left behind,
            // and a queue it could not read is read now.
            let idle = self.with_work(conn, |work| work.idle()) != Some(false);
            if idle && (!worked || connection.retry.is_none()) {
                return Ok(());
            }
        }
        Ok(())
    }

    fn with_work<T>(&self, conn: &str, read: impl FnOnce(&mut Work) -> T) -> Option<T> {
        self.wire.work.borrow_mut().get_mut(conn).map(read)
    }

    /// Answers one queued message on `connection`: its `hello`, or a request
    /// within the connection's ids and rate.
    async fn take(
        &self,
        socket: &H::Socket,
        connection: &mut Connection,
        queued: Queued,
    ) -> Result<()> {
        let inbound = if connection.generation.is_none() {
            Inbound::Hello(queued.line)
        } else {
            let read = match queued.request {
                Some(request) => Ok(request),
                None => frames::request(&queued.line),
            };
            let Ok((id, request)) = read else {
                return self.host.close(socket, 1008, "bad wire frame");
            };
            if !queued.duplicate
                && let Some(id) = id
                && !remember(&mut connection.ids, id)
            {
                return Ok(());
            }
            let now = self.host.now_ms();
            #[expect(
                clippy::cast_precision_loss,
                reason = "elapsed milliseconds stay far below 2^53"
            )]
            let refilled = connection.rate + (now - connection.rate_at) as f64 * RATE_REFILL;
            connection.rate = refilled.min(RATE_BURST) - 1.0;
            connection.rate_at = now;
            if connection.rate < 0.0 {
                return self.host.close(socket, 1008, "message rate");
            }
            Inbound::Request {
                id,
                request: Box::new(request),
                duplicate: queued.duplicate,
            }
        };
        // Fence the id before any await or durable command. A connection
        // that lost its reply can reread or recover a domain receipt on
        // reconnect.
        self.save(socket, connection)?;
        self.answer(socket, connection, inbound).await
    }

    /// The connection of an open `socket`; none when it is closed or its
    /// connection cannot be read.
    fn open_connection(&self, socket: &H::Socket) -> Option<Connection> {
        if !matches!(self.host.buffered(socket), Ok(Some(_))) {
            return None;
        }
        self.connection(socket).ok().flatten()
    }

    /// Closes an open `socket` whose delivery failed.
    fn failed(&self, socket: &H::Socket) {
        if matches!(self.host.buffered(socket), Ok(Some(_))) {
            // The socket is lost either way.
            let _ = self.host.close(socket, 1011, "wire delivery failed");
        }
    }
}

/// The tag `principal`'s sockets are accepted under, which finds them
/// across hibernation.
#[must_use]
pub fn principal_tag(principal: &str) -> String {
    digest_parts(&["home-socket", principal])
}

/// Records `id` in `ranges`; answers false when it was already seen.
fn remember(ranges: &mut Vec<[RequestId; 2]>, id: RequestId) -> bool {
    let at = ranges
        .iter()
        .position(|[_, end]| end.saturating_add(1) >= id)
        .unwrap_or(ranges.len());
    if let Some(&[start, end]) = ranges.get(at) {
        if start <= id && id <= end {
            return false;
        }
        if end.checked_add(1) == Some(id) {
            ranges[at][1] = id;
            if let Some(&[next, last]) = ranges.get(at + 1)
                && id.checked_add(1) == Some(next)
            {
                ranges[at][1] = last;
                ranges.remove(at + 1);
            }
            return true;
        }
        if id.checked_add(1) == Some(start) {
            ranges[at][0] = id;
            return true;
        }
    }
    ranges.insert(at, [id, id]);
    if ranges.len() > MAX_ID_RANGES {
        // Reserve the oldest hole rather than disconnecting the client or
        // forgetting the identities that surrounded it.
        let merged = [ranges[0][0], ranges[1][1]];
        ranges.splice(0..2, [merged]);
    }
    true
}

/// Request id ranges as saved: decimal strings, so any `u64` survives
/// JavaScript.
pub(super) mod id_ranges {
    use plakd_wire_types::wire::RequestId;
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        ranges: &[[RequestId; 2]],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            ranges
                .iter()
                .map(|[start, end]| [start.to_string(), end.to_string()]),
        )
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<[RequestId; 2]>, D::Error> {
        Vec::<[String; 2]>::deserialize(deserializer)?
            .into_iter()
            .map(|[start, end]| {
                Ok([
                    start.parse().map_err(D::Error::custom)?,
                    end.parse().map_err(D::Error::custom)?,
                ])
            })
            .collect()
    }
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Keeps `ticket` for `verified` until its upgrade is due; answers
    /// false when too many tickets wait.
    fn issue_ticket(&self, ticket: &str, verified: &str, now: i64) -> Result<bool> {
        self.sweep_tickets(now)?;
        let sql = self.object.sql();
        let waiting = sql
            .optional(
                concat!("SELECT ", sql_i64!("count(*)"), " FROM home_wire_ticket"),
                &[],
                |row| row.i64(0),
            )?
            .unwrap_or_default();
        if waiting >= MAX_TICKETS {
            return Ok(false);
        }
        sql.run(
            "INSERT INTO home_wire_ticket VALUES(?1,?2,?3)",
            &[Text(ticket), Text(verified), I64(now + HELLO_MS)],
        )?;
        Ok(true)
    }

    /// Spends `ticket`; answers its verified identity (JSON) and deadline.
    fn take_ticket(&self, ticket: &str) -> Result<Option<(String, i64)>> {
        let sql = self.object.sql();
        let entry = sql.optional(
            concat!(
                "SELECT verified,",
                sql_i64!("until"),
                " FROM home_wire_ticket WHERE ticket=?1"
            ),
            &[Text(ticket)],
            |row| Ok((row.text(0)?.to_owned(), row.i64(1)?)),
        )?;
        sql.run(
            "DELETE FROM home_wire_ticket WHERE ticket=?1",
            &[Text(ticket)],
        )?;
        Ok(entry)
    }

    fn sweep_tickets(&self, now: i64) -> Result<()> {
        self.object
            .sql()
            .run("DELETE FROM home_wire_ticket WHERE until<=?1", &[I64(now)])?;
        Ok(())
    }
}
