//! One authenticated protocol 14 connection over a WebSocket.
//!
//! A task owns the socket and runs the [`Exchange`] over it: it sends for
//! [`Requests`], hands each its answer, and passes every other frame to
//! [`Events`]. [`Connection`] is both halves together. While the task reads,
//! a ping goes out every 20 seconds, as the web client sends it; when nothing
//! at all arrives between two, the connection closes. A message the client
//! cannot read and a request that gets no answer do not close it. Either half
//! works without the other; the socket closes when both are gone.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use plakd_wire_types::v14::{self, HostFrame};
use plakd_wire_types::wire::{self, BlobChunk, Welcome};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout_at};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

use crate::transport::{self, Stream};
use crate::view::Row;
use crate::wire::{
    Answer, Event, Exchange, PING_INTERVAL, REQUEST_WAIT, Received, Skipped, WELCOME_WAIT,
};
use crate::{Error, Host, Result};

/// Unread frames past which the task stops reading, unless a request waits:
/// the host then holds back and coalesces what a slow reader would miss.
const UNREAD: usize = 64;
/// Messages queued for the task; a caller past them waits.
const QUEUED: usize = 16;
/// The longest one message takes to write before the host counts as gone.
const WRITE_WAIT: Duration = Duration::from_secs(60);

/// What the task sends for a [`Requests`].
enum Command {
    /// A request, and where its answer goes.
    Request(v14::Op, Answered),
    /// One blob part.
    Blob(BlobChunk),
}

/// Told a request's answer, and how many events came before it.
type Answered = oneshot::Sender<(Result<Answer>, u64)>;

/// Told a message's request number once it is written, 0 for a blob part, or
/// why it could not be sent.
type Written = oneshot::Sender<Result<u64>>;

/// Why the connection ended, for whoever asks once it has.
#[derive(Clone, Default)]
struct End(Arc<OnceLock<Error>>);

impl End {
    fn error(&self) -> Error {
        self.0
            .get()
            .map_or_else(|| Error::Closed("the connection ended".into()), Error::copy)
    }
}

/// The half that sends requests. Clones share the connection, and any
/// number of requests can wait at once.
#[derive(Clone)]
pub struct Requests {
    commands: mpsc::Sender<(Command, Written)>,
    /// Closes with the last clone, which the task sees even while it takes
    /// no command.
    _open: mpsc::Sender<Infallible>,
    end: End,
}

impl Requests {
    /// Sends a request and returns once it is written, before its answer.
    pub async fn send(&self, op: v14::Op) -> Result<Pending> {
        let (answered, answer) = oneshot::channel();
        let id = self.write(Command::Request(op, answered)).await?;
        Ok(Pending {
            id,
            until: Instant::now() + REQUEST_WAIT,
            answer,
            after: 0,
            requests: self.clone(),
        })
    }

    /// Sends a request and waits for its answer.
    pub async fn request(&self, op: v14::Op) -> Result<Answer> {
        self.send(op).await?.answer().await
    }

    /// [`Requests::request`] for a common wire operation.
    pub async fn call(&self, op: wire::Op) -> Result<Answer> {
        self.request(crate::wire::op(op)?).await
    }

    /// `row` of `attachment` with its whole body, as [`crate::view::whole`]
    /// reads it.
    pub async fn whole(&self, attachment: u64, agent: Option<&str>, row: &Row) -> Result<Row> {
        crate::view::whole(attachment, agent, row, |op| self.request(op)).await
    }

    /// Sends one blob part, before the request that names it.
    pub async fn blob(&self, chunk: BlobChunk) -> Result<()> {
        self.write(Command::Blob(chunk)).await.map(drop)
    }

    async fn write(&self, command: Command) -> Result<u64> {
        let (written, done) = oneshot::channel();
        // `written` is dropped once the connection has ended, and only then.
        let _ = self.commands.send((command, written)).await;
        done.await.unwrap_or_else(|_| Err(self.end.error()))
    }
}

/// A request on its way to its answer. Dropping it gives the request up: an
/// answer that still comes is ignored.
pub struct Pending {
    id: u64,
    /// When the request has waited long enough.
    until: Instant,
    answer: oneshot::Receiver<(Result<Answer>, u64)>,
    /// How many events came before the answer, once that is here: it can
    /// overtake those still unread.
    pub(crate) after: u64,
    requests: Requests,
}

impl Pending {
    /// The request's number, which [`crate::View::older_failed`] takes.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Waits until [`REQUEST_WAIT`] after the request was written. After
    /// that only the request is given up; the connection goes on. A call can
    /// be dropped and made again until one returned.
    pub async fn answer(&mut self) -> Result<Answer> {
        match timeout_at(self.until, &mut self.answer).await {
            Ok(Ok((answer, after))) => {
                self.after = after;
                answer
            }
            Ok(Err(_)) => Err(self.requests.end.error()),
            Err(_) => Err(Error::Timeout("the host's answer")),
        }
    }
}

/// The half that receives everything that answers no request.
pub struct Events {
    received: mpsc::Receiver<Event>,
    /// How many were read.
    pub(crate) read: u64,
    end: End,
}

impl Events {
    /// The next event, or why the connection ended once every event that
    /// came before is read.
    pub async fn next(&mut self) -> Result<Event> {
        let event = self.received.recv().await;
        self.read += 1;
        event.ok_or_else(|| self.end.error())
    }
}

/// One open connection.
pub struct Connection {
    pub(crate) requests: Requests,
    pub(crate) events: Events,
    welcome: Welcome,
    host: Host,
    binary_id: String,
    caps: &'static [&'static str],
    /// Told of every unreadable message read here.
    pub(crate) report: fn(&Skipped),
    /// The attached view's resync the host has not answered.
    pub(crate) resync: Option<Pending>,
    /// When its failed resync is asked for again.
    pub(crate) resync_at: Option<Instant>,
    /// The request for the older page a view waits for, and its answer while
    /// that is still to come.
    pub(crate) older: Option<(u64, Option<Pending>)>,
    /// The attachment on which a queue edit was sent whose verdict, which names
    /// only the message, did not come.
    pub(crate) undecided: Option<u64>,
}

impl Connection {
    /// Opens `/wire`, sends Hello and waits for Welcome. It asks for
    /// [`v14::ROW_ORIGINS`], which [`Connection::wait`] needs.
    pub async fn open(host: &Host, binary_id: &str) -> Result<Self> {
        Self::open_with(host, binary_id, &[v14::ROW_ORIGINS]).await
    }

    /// [`Connection::open`] for a client that supports the optional functions
    /// `caps`. The host serves those that its [`Connection::welcome`] names.
    pub async fn open_with(
        host: &Host,
        binary_id: &str,
        caps: &'static [&'static str],
    ) -> Result<Self> {
        let socket = transport::websocket(host).await?;
        Self::over(socket, host, binary_id, caps).await
    }

    async fn over(
        socket: WebSocketStream<Stream>,
        host: &Host,
        binary_id: &str,
        caps: &'static [&'static str],
    ) -> Result<Self> {
        let (exchange, hello) = Exchange::open(binary_id, caps)?;
        let (sink, stream) = socket.split();
        let mut link = Link {
            sink,
            stream,
            exchange,
            unread: VecDeque::new(),
            received: 0,
        };
        let welcome = tokio::time::timeout(WELCOME_WAIT, link.welcome(hello))
            .await
            .map_err(|_| Error::Handshake("no welcome within 10 seconds".into()))??;
        let (commands, queue) = mpsc::channel(QUEUED);
        let (held, open) = mpsc::channel(1);
        let (sender, received) = mpsc::channel(1);
        let end = End::default();
        tokio::spawn(link.run(queue, open, sender, end.clone()));
        Ok(Self {
            requests: Requests {
                commands,
                _open: held,
                end: end.clone(),
            },
            events: Events {
                received,
                read: 0,
                end,
            },
            welcome,
            host: host.clone(),
            binary_id: binary_id.to_owned(),
            caps,
            report: |_| {},
            resync: None,
            resync_at: None,
            older: None,
            undecided: None,
        })
    }

    /// Calls `report` for each message the client cannot read, as soon as a
    /// call reads it, and also after a reconnect. [`Connection::split`]
    /// leaves the reports to [`Events`].
    #[must_use]
    pub fn on_skipped(mut self, report: fn(&Skipped)) -> Self {
        self.report = report;
        self
    }

    /// A new connection to the same host.
    pub(crate) async fn reopen(&self) -> Result<Self> {
        let connection = Self::open_with(&self.host, &self.binary_id, self.caps).await?;
        Ok(connection.on_skipped(self.report))
    }

    /// The half that sends requests and the half that receives everything
    /// but their answers, for a client that does both at once.
    pub fn split(self) -> (Requests, Events) {
        (self.requests, self.events)
    }

    /// The host's Welcome.
    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// The host this connection reached.
    pub fn host(&self) -> &Host {
        &self.host
    }

    /// Sends a request and waits for its answer, keeping other frames for
    /// [`Connection::next`].
    pub async fn request(&mut self, op: v14::Op) -> Result<Answer> {
        self.requests.request(op).await
    }

    /// [`Connection::request`] for a common wire operation.
    pub async fn call(&mut self, operation: wire::Op) -> Result<Answer> {
        self.requests.call(operation).await
    }

    /// The next frame that answers no request. A message the client cannot
    /// read is passed over once [`Connection::on_skipped`] reported it.
    pub async fn next(&mut self) -> Result<HostFrame> {
        loop {
            match self.events.next().await? {
                Event::Frame(frame) => return Ok(frame),
                Event::Skipped(skipped) => (self.report)(&skipped),
            }
        }
    }
}

/// The socket and the exchange over it, as the task owns them.
struct Link {
    sink: SplitSink<WebSocketStream<Stream>, Message>,
    stream: SplitStream<WebSocketStream<Stream>>,
    exchange: Exchange<Answered>,
    /// What [`Events`] has not taken yet.
    unread: VecDeque<Event>,
    /// How many events came.
    received: u64,
}

/// Reads one message; `None` when it holds no text. Dropping the future
/// loses nothing.
async fn read(stream: &mut SplitStream<WebSocketStream<Stream>>) -> Result<Option<Utf8Bytes>> {
    match stream.next().await {
        None => Err(Error::Closed("the host closed the socket".into())),
        Some(Err(error)) => Err(Error::Socket(error.into())),
        Some(Ok(Message::Text(text))) => Ok(Some(text)),
        Some(Ok(Message::Close(frame))) => Err(Error::Closed(frame.map_or_else(
            || "the host closed the socket".into(),
            |frame| format!("{} {}", u16::from(frame.code), frame.reason),
        ))),
        Some(Ok(_)) => Ok(None),
    }
}

impl Link {
    /// Sends `hello` and waits for the Welcome.
    async fn welcome(&mut self, hello: String) -> Result<Welcome> {
        let sent = self.sink.send(Message::text(hello)).await;
        sent.map_err(|error| Error::Socket(error.into()))?;
        loop {
            if let Some(text) = read(&mut self.stream).await?
                && let Some(Received::Welcome(welcome)) = self.exchange.receive(&text)?
            {
                return Ok(welcome);
            }
        }
    }

    async fn run(
        mut self,
        mut commands: mpsc::Receiver<(Command, Written)>,
        open: mpsc::Receiver<Infallible>,
        events: mpsc::Sender<Event>,
        end: End,
    ) {
        let mut writing = None;
        let served = self.serve(&mut commands, open, &mut writing, &events);
        if let Err(error) = served.await {
            let _ = end.0.set(error);
        }
        // Requests learn the end now, `Events` after what came before it.
        drop((writing, commands, self.exchange, self.sink, self.stream));
        for event in self.unread {
            if events.send(event).await.is_err() {
                break;
            }
        }
    }

    /// Serves both halves until the connection fails or both are gone.
    /// `writing` is whom to tell the number of the message on its way out;
    /// nobody asks for a ping's.
    async fn serve(
        &mut self,
        commands: &mut mpsc::Receiver<(Command, Written)>,
        mut open: mpsc::Receiver<Infallible>,
        writing: &mut Option<(u64, Written)>,
        events: &mpsc::Sender<Event>,
    ) -> Result<()> {
        let mut keepalive = interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // When the message on its way out has taken too long.
        let mut stalled: Option<Instant> = None;
        let mut requesting = true;
        loop {
            self.exchange.cancel(|_, waiter| waiter.is_closed());
            let reading = self.unread.len() < UNREAD || self.exchange.waiting();
            let message = tokio::select! {
                biased;
                Some((command, written)) = commands.recv(), if stalled.is_none() => {
                    if written.is_closed() {
                        // Its caller stopped waiting before it was sent.
                        continue;
                    }
                    let message = match command {
                        Command::Request(op, answer) => self.exchange.request(op, answer),
                        Command::Blob(chunk) => crate::wire::blob(chunk).map(|part| (0, part)),
                    };
                    match message {
                        Ok((id, message)) => {
                            *writing = Some((id, written));
                            message
                        }
                        Err(error) => {
                            let _ = written.send(Err(error));
                            continue;
                        }
                    }
                }
                // Reading goes on meanwhile: a host that is itself stuck
                // sending would otherwise never take the message.
                flushed = timeout_at(stalled.unwrap_or_else(Instant::now), self.sink.flush()), if stalled.is_some() => {
                    flushed
                        .map_err(|_| Error::Closed("the host stopped reading".into()))?
                        .map_err(|error| Error::Socket(error.into()))?;
                    stalled = None;
                    if let Some((id, written)) = writing.take() {
                        let _ = written.send(Ok(id));
                    }
                    continue;
                }
                _ = open.recv(), if requesting => {
                    requesting = false;
                    continue;
                }
                () = events.closed(), if !requesting => return Ok(()),
                room = events.reserve(), if !self.unread.is_empty() => {
                    match room {
                        Ok(room) => if let Some(event) = self.unread.pop_front() {
                            room.send(event);
                        },
                        Err(_) => self.unread.clear(),
                    }
                    continue;
                }
                text = read(&mut self.stream), if reading => {
                    let Some(text) = text? else { continue };
                    match self.exchange.receive(&text)? {
                        Some(Received::Answer(waiter, answer)) => {
                            let _ = waiter.send((answer, self.received));
                        }
                        Some(Received::Event(event)) if !events.is_closed() => {
                            self.unread.push_back(event);
                            self.received += 1;
                        }
                        _ => {}
                    }
                    continue;
                }
                _ = keepalive.tick(), if reading && stalled.is_none() => self.exchange.ping()?,
            };
            stalled = Some(Instant::now() + WRITE_WAIT);
            let started = self.sink.feed(Message::text(message)).await;
            started.map_err(|error| Error::Socket(error.into()))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use plakd_wire_types::views::transcript::{Lane, NoticeScope, RowKey, TranscriptRow};
    use plakd_wire_types::wire::NodeAddress;
    use serde_json::{Value, json};
    use std::pin::Pin;
    use std::sync::atomic::Ordering;
    use std::task::{Context, Poll};
    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::*;
    use crate::View;
    use crate::session::{Mode, Outcome, Until};
    use crate::view::tests::{event, history, newest, sent, stream};
    use plakd_wire_types::SessionObservation;
    use plakd_wire_types::intent::SessionIntent;
    use plakd_wire_types::observation::{TurnLifecycle, TurnPhase};

    /// The host's end of a connection.
    struct Peer(WebSocketStream<tokio::io::DuplexStream>);

    impl Peer {
        async fn send(&mut self, frame: Value) {
            self.0.send(Message::text(frame.to_string())).await.unwrap();
        }

        async fn answer(&mut self, request: &Value, answer: Value) {
            self.send(json!({"frame":"response","id":request["id"],"outcome":{"ok":answer}}))
                .await;
        }

        /// The client's next message; `None` once it closed the socket.
        async fn read(&mut self) -> Option<Value> {
            let message = self.0.next().await?.ok()?;
            Some(serde_json::from_slice(&message.into_data()).unwrap())
        }

        async fn attached(&mut self) {
            self.attached_as(1).await;
        }

        async fn attached_as(&mut self, attachment: u64) {
            let attach = asked(self, "attach").await;
            let mode = json!({"mode":"first_page"});
            let attached = json!({"answer":"attached","attachment":attachment,"transcript":mode});
            self.answer(&attach, attached).await;
        }

        async fn frame(&mut self, frame: &HostFrame) {
            self.send(serde_json::to_value(frame).unwrap()).await;
        }

        async fn detached(&mut self, attachment: u64) {
            self.send(json!({"frame":"detached","attachment":attachment}))
                .await;
        }
    }

    async fn connect() -> (Connection, Peer) {
        let (near, far) = tokio::io::duplex(1 << 16);
        connect_over(Box::new(near), far).await
    }

    async fn connect_over(near: Stream, far: tokio::io::DuplexStream) -> (Connection, Peer) {
        let welcome = json!({"frame":"welcome","proto":14,"binary_id":"host","extension":null,
            "host_generation":1,"state_key":"k","caps":[]});
        let (connection, peer) = open_over(near, far, welcome).await;
        (connection.unwrap(), peer)
    }

    async fn open_over(
        near: Stream,
        far: tokio::io::DuplexStream,
        welcome: Value,
    ) -> (Result<Connection>, Peer) {
        let host = Host::new(
            "test".into(),
            serde_json::from_value(json!({"url":"http://127.0.0.1:1"})).unwrap(),
        )
        .unwrap();
        let mut peer = Peer(WebSocketStream::from_raw_socket(far, Role::Server, None).await);
        let near = WebSocketStream::from_raw_socket(near, Role::Client, None).await;
        let open = Connection::over(near, &host, "me", &[]);
        let welcome = async {
            assert_eq!(peer.read().await.unwrap()["frame"], "hello");
            peer.send(welcome).await;
        };
        let (connection, ()) = tokio::join!(open, welcome);
        (connection, peer)
    }

    fn attachment(event: &Event) -> u64 {
        let Event::Frame(frame) = event else {
            panic!("unexpected {event:?}");
        };
        match frame {
            HostFrame::Shared(shared) => match shared.as_inner() {
                wire::HostFrame::Detached { attachment } => *attachment,
                other => panic!("unexpected frame {other:?}"),
            },
            HostFrame::Draft(other) => panic!("unexpected frame {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn requests_wait_together_while_updates_arrive() {
        let (connection, mut peer) = connect().await;
        let (requests, mut events) = connection.split();
        let watch = || wire::Op::WatchSessions {
            include_archived: false,
        };
        let host = async {
            let first = peer.read().await.unwrap();
            let second = peer.read().await.unwrap();
            // More than the task keeps for a reader when nothing waits.
            for attachment in 0..2 * UNREAD as u64 {
                peer.detached(attachment).await;
            }
            peer.answer(&second, json!({"answer":"watching","attachment":2}))
                .await;
            peer.answer(&first, json!({"answer":"watching","attachment":1}))
                .await;
        };
        let (first, second, ()) =
            tokio::join!(requests.call(watch()), requests.call(watch()), host);
        for (answer, expected) in [(first, 1), (second, 2)] {
            assert!(
                matches!(answer, Ok(Answer::Wire(wire::Answer::Watching { attachment }))
                if attachment == expected)
            );
        }
        for expected in 0..2 * UNREAD as u64 {
            assert_eq!(attachment(&events.next().await.unwrap()), expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_cut_row_is_read_whole_while_updates_arrive() {
        let (connection, mut peer) = connect().await;
        let (requests, mut events) = connection.split();
        let key = RowKey::new(3, Lane::Runtime, 0);
        let mut row = Row {
            key,
            row: TranscriptRow::assistant("é"),
            truncated: Some(3),
            origin: None,
            turn: None,
            caught_up: false,
        };
        let cut = row.clone();
        let read = tokio::spawn(async move {
            let whole = requests.whole(4, None, &cut).await.unwrap();
            // A row held whole is not read.
            assert_eq!(requests.whole(4, None, &whole).await.unwrap(), whole);
            whole
        });
        for (offset, text, last) in [(0, "éa", false), (3, "bc", true)] {
            let request = peer.read().await.unwrap();
            assert_eq!(
                request["op"],
                json!({"op":"read_transcript_row","attachment":4,
                "row":key,"offset":offset})
            );
            peer.detached(offset).await;
            let end = offset + text.len() as u64;
            peer.answer(
                &request,
                json!({"answer":"transcript_row","row":key,
                "offset":offset,"end":end,"text":text,"last":last}),
            )
            .await;
            assert_eq!(attachment(&events.next().await.unwrap()), offset);
        }
        row.row = TranscriptRow::assistant("éabc");
        row.truncated = None;
        assert_eq!(read.await.unwrap(), row);
    }

    #[tokio::test(start_paused = true)]
    async fn a_missed_ping_ends_both_halves_and_an_answered_one_does_not() {
        let (connection, mut peer) = connect().await;
        let (requests, mut events) = connection.split();
        let start = Instant::now();
        let host = async {
            let first = peer.read().await.unwrap();
            assert_eq!(
                (first["op"]["op"].as_str(), start.elapsed()),
                (Some("ping"), PING_INTERVAL)
            );
            peer.answer(&first, json!({"answer":"pong"})).await;
            assert_eq!(peer.read().await.unwrap()["op"]["op"], "ping");
            assert!(peer.read().await.is_none());
        };
        let (ended, ()) = tokio::join!(events.next(), host);
        assert!(matches!(ended, Err(Error::Closed(why)) if why.contains("pings")));
        assert_eq!(start.elapsed(), 3 * PING_INTERVAL);
        assert!(matches!(requests.call(wire::Op::Ping).await,
            Err(Error::Closed(why)) if why.contains("pings")));
    }

    #[tokio::test(start_paused = true)]
    async fn either_half_works_alone_and_the_socket_closes_with_the_last() {
        let (connection, mut peer) = connect().await;
        let (requests, events) = connection.split();
        for attachment in 0..3 {
            peer.detached(attachment).await;
        }
        // The task holds these unread when their reader goes.
        tokio::time::sleep(PING_INTERVAL / 2).await;
        drop(events);
        let host = async {
            for attachment in 0..2 * UNREAD as u64 {
                peer.detached(attachment).await;
            }
            let request = peer.read().await.unwrap();
            peer.answer(&request, json!({"answer":"pong"})).await;
        };
        let (answer, ()) = tokio::join!(requests.call(wire::Op::Ping), host);
        assert!(matches!(answer, Ok(Answer::Wire(wire::Answer::Pong))));
        drop(requests);
        assert!(peer.read().await.is_none());

        let (connection, mut peer) = connect().await;
        let (requests, mut events) = connection.split();
        drop(requests);
        let host = async {
            let ping = peer.read().await.unwrap();
            peer.answer(&ping, json!({"answer":"pong"})).await;
            peer.detached(7).await;
        };
        let (frame, ()) = tokio::join!(events.next(), host);
        assert_eq!(attachment(&frame.unwrap()), 7);
        drop(events);
        assert!(peer.read().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_reaches_every_waiter_and_the_reader_after_its_frames() {
        let (connection, mut peer) = connect().await;
        let (requests, mut events) = connection.split();
        let host = async {
            peer.read().await.unwrap();
            peer.read().await.unwrap();
            for attachment in 0..3 {
                peer.detached(attachment).await;
            }
            peer.send(json!({"frame":"bye"})).await;
        };
        let (first, second, ()) = tokio::join!(
            requests.call(wire::Op::Ping),
            requests.call(wire::Op::Ping),
            host
        );
        for ended in [first, second, requests.call(wire::Op::Ping).await] {
            assert!(matches!(ended, Err(Error::Closed(why)) if why == "the host said bye"));
        }
        for expected in 0..3 {
            assert_eq!(attachment(&events.next().await.unwrap()), expected);
        }
        assert!(
            matches!(events.next().await, Err(Error::Closed(why)) if why == "the host said bye")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_request_fails_alone_and_its_late_answer_is_ignored() {
        let (connection, mut peer) = connect().await;
        let (requests, mut events) = connection.split();
        let start = Instant::now();
        let request = || requests.call(wire::Op::SessionOptions { workspace: None });
        let host = async {
            let first = peer.read().await.unwrap();
            let second = loop {
                let request = peer.read().await.unwrap();
                if request["op"]["op"] != "ping" {
                    break request;
                }
                peer.answer(&request, json!({"answer":"pong"})).await;
            };
            for request in [first, second] {
                peer.answer(&request, json!({"answer":"pong"})).await;
            }
            peer.detached(1).await;
        };
        let client = async {
            let error = request().await.unwrap_err();
            assert!(matches!(error, Error::Timeout(_)) && !error.disconnected());
            assert_eq!(start.elapsed(), REQUEST_WAIT);
            assert!(matches!(
                request().await,
                Ok(Answer::Wire(wire::Answer::Pong))
            ));
            assert_eq!(attachment(&events.next().await.unwrap()), 1);
        };
        tokio::join!(host, client);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_message_or_answer_leaves_the_connection_open() {
        let (connection, mut peer) = connect().await;
        let (requests, mut events) = connection.split();
        let host = async {
            let request = peer.read().await.unwrap();
            peer.send(json!({"frame":"news","attachment":3})).await;
            peer.answer(&request, json!({"answer":"news"})).await;
            let request = peer.read().await.unwrap();
            peer.answer(&request, json!({"answer":"pong"})).await;
            peer.detached(1).await;
        };
        let client = async {
            let unreadable = requests.call(wire::Op::Ping).await;
            assert!(matches!(unreadable, Err(Error::Decode(_))));
            assert!(requests.call(wire::Op::Ping).await.is_ok());
            let Event::Skipped(skipped) = events.next().await.unwrap() else {
                panic!("the message was not reported");
            };
            assert_eq!(skipped.kind.as_deref(), Some("news"));
            assert_eq!(attachment(&events.next().await.unwrap()), 1);
        };
        tokio::join!(host, client);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_given_up_no_longer_lets_unread_frames_pile_up() {
        let (connection, mut peer) = connect().await;
        let (requests, _events) = connection.split();
        let (sent, taken) = tokio::sync::watch::channel(0);
        tokio::spawn(async move {
            peer.read().await.unwrap();
            for attachment in 0..10_000 {
                peer.detached(attachment).await;
                sent.send_replace(attachment);
            }
        });
        drop(
            requests
                .send(crate::wire::op(wire::Op::Ping).unwrap())
                .await,
        );
        tokio::time::sleep(PING_INTERVAL).await;
        // The socket buffers what the task leaves unread.
        assert!(*taken.borrow() < 5_000, "{} frames unread", *taken.borrow());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_write_ends_the_connection_and_does_not_stop_reading() {
        let (connection, mut peer) = connect().await;
        let (requests, mut events) = connection.split();
        let start = Instant::now();
        let blob = tokio::spawn(async move {
            requests
                .blob(BlobChunk {
                    id: "b".into(),
                    offset: 0,
                    last: true,
                    data: "A".repeat(1 << 20),
                })
                .await
        });
        // The host takes nothing, and sends more than the socket buffers.
        for expected in 0..5_000 {
            let read = async {
                peer.detached(expected).await;
                assert_eq!(attachment(&events.next().await.unwrap()), expected);
            };
            let read = tokio::time::timeout(PING_INTERVAL, read).await;
            read.expect("reading goes on during a write");
        }
        let ended = tokio::time::timeout(3 * WRITE_WAIT, events.next()).await;
        let blob = blob.await.unwrap();
        for ended in [ended.expect("the connection ends").map(drop), blob] {
            assert!(matches!(ended, Err(Error::Closed(why)) if why.contains("stopped reading")));
        }
        assert_eq!(start.elapsed(), WRITE_WAIT);
    }

    /// A socket that fails every write once told to, and still reads.
    struct Unwritable(tokio::io::DuplexStream, Arc<std::sync::atomic::AtomicBool>);

    impl tokio::io::AsyncRead for Unwritable {
        fn poll_read(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_read(context, buffer)
        }
    }

    impl tokio::io::AsyncWrite for Unwritable {
        fn poll_write(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.1.load(Ordering::Relaxed) {
                return Poll::Ready(Err(std::io::Error::other("no route")));
            }
            Pin::new(&mut self.0).poll_write(context, bytes)
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(context)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(context)
        }
    }

    /// Notes, at the moment a caller is woken, whether the reason is there: a
    /// caller on another thread can read it that soon.
    struct Woken(End, OnceLock<bool>);

    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            let _ = self.1.set(self.0.0.get().is_some());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_write_tells_its_caller_why() {
        let broken = Arc::default();
        let (near, far) = tokio::io::duplex(1 << 16);
        let (connection, _peer) =
            connect_over(Box::new(Unwritable(near, Arc::clone(&broken))), far).await;
        broken.store(true, Ordering::Relaxed);
        let requests = connection.requests;
        let woken = Arc::new(Woken(requests.end.clone(), OnceLock::new()));
        let mut call = std::pin::pin!(requests.call(wire::Op::Ping));
        let waker = Arc::clone(&woken).into();
        let polled = call.as_mut().poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(woken.1.get(), Some(&true));
        let failed = call.await;
        assert!(matches!(failed, Err(Error::Socket(_))), "{failed:?}");
    }

    const SECOND: Duration = Duration::from_secs(1);

    /// Starts a message larger than the socket takes while the host does not
    /// read. A second has passed.
    async fn stall(requests: &Requests) {
        let part = BlobChunk {
            id: "b".into(),
            offset: 0,
            last: true,
            data: "A".repeat(1 << 20),
        };
        let blob = tokio::time::timeout(SECOND, requests.blob(part)).await;
        assert!(blob.is_err(), "the write did not stall");
    }

    #[tokio::test(start_paused = true)]
    async fn the_socket_closes_with_the_last_half_during_a_stalled_write() {
        let (connection, mut peer) = connect().await;
        let (requests, events) = connection.split();
        stall(&requests).await;
        drop(requests);
        tokio::time::sleep(SECOND).await;
        let detached = || Message::text(r#"{"frame":"detached","attachment":1}"#);
        assert!(peer.0.send(detached()).await.is_ok());
        drop(events);
        tokio::time::sleep(SECOND).await;
        assert!(peer.0.send(detached()).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_given_up_before_it_is_sent_is_not_sent() {
        let (connection, mut peer) = connect().await;
        let (requests, _events) = connection.split();
        stall(&requests).await;
        let interrupt = wire::Op::WatchSessions {
            include_archived: true,
        };
        let given_up = tokio::time::timeout(SECOND, requests.call(interrupt)).await;
        assert!(given_up.is_err());
        let host = async {
            assert_eq!(peer.read().await.unwrap()["frame"], "blob");
            let request = peer.read().await.unwrap();
            assert_eq!(request["op"]["op"], "session_options");
            peer.answer(&request, json!({"answer":"pong"})).await;
        };
        let options = requests.call(wire::Op::SessionOptions { workspace: None });
        let (answer, ()) = tokio::join!(options, host);
        assert!(answer.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn an_unread_connection_holds_the_host_back_and_survives() {
        let (mut connection, mut peer) = connect().await;
        let sent = std::cell::Cell::new(0);
        let host = async {
            // The task pauses with this ping's answer behind the flood.
            let ping = peer.read().await.unwrap();
            for attachment in 0..10_000 {
                peer.detached(attachment).await;
                sent.set(attachment + 1);
                if attachment % 1_000 == 0 {
                    // The network: the task finds nothing to read for a while.
                    tokio::time::sleep(PING_INTERVAL / 1_000).await;
                }
            }
            peer.answer(&ping, json!({"answer":"pong"})).await;
        };
        let reader = async {
            // Well past two pings: an idle reader is not a dead host.
            tokio::time::sleep(5 * PING_INTERVAL).await;
            // The socket buffers what the task leaves unread.
            assert!(sent.get() < 5_000, "{} frames taken unread", sent.get());
            for expected in 0..10_000 {
                assert_eq!(
                    attachment(&Event::Frame(connection.next().await.unwrap())),
                    expected
                );
            }
            tokio::time::sleep(PING_INTERVAL).await;
        };
        tokio::join!(host, reader);
        assert!(!connection.events.received.is_closed());
    }

    fn snapshot(anchor: u64, text: &str, older: u64) -> HostFrame {
        sent(newest(1, older, &[(anchor, text)]))
    }

    fn busy(seq: u64, busy: bool) -> HostFrame {
        let busy = SessionObservation::SetBusy(busy);
        event(seq, v14::Observation::unchanged(busy).unwrap())
    }

    fn node() -> NodeAddress {
        NodeAddress {
            tree_id: "t".into(),
            agent_id: "t".into(),
        }
    }

    async fn attach(connection: &mut Connection, peer: &mut Peer, first: HostFrame) -> View {
        let host = async {
            peer.attached().await;
            peer.frame(&first).await;
            peer.frame(&busy(1, true)).await;
        };
        let node = node();
        let (view, ()) = tokio::join!(connection.attach(&node), host);
        view.unwrap()
    }

    fn texts(view: &View) -> Vec<&str> {
        view.rows().filter_map(|row| row.row.text()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_page_a_call_gave_up_on_serves_the_next_call() {
        let (mut connection, mut peer) = connect().await;
        let first = snapshot(5, "five", 1);
        let mut view = attach(&mut connection, &mut peer, first).await;
        let older = connection.older(&mut view, &|_| false);
        assert!(
            tokio::time::timeout(PING_INTERVAL / 2, older)
                .await
                .is_err()
        );
        let host = async {
            let request = peer.read().await.unwrap();
            assert_eq!(request["op"]["cursor"], "before 5");
            peer.answer(&request, json!({"answer":"history_started"}))
                .await;
            let id = request["id"].as_u64().unwrap();
            let page = history(id, 0, true, 1, &[(4, "four")]);
            let mut page = serde_json::to_value(page).unwrap();
            page["older_cursor"] = json!("before 4");
            peer.send(page).await;
            // The page is not asked for again; the next one can be refused.
            let request = peer.read().await.unwrap();
            assert_eq!(request["op"]["cursor"], "before 4");
            peer.send(json!({"frame":"response","id":request["id"],
                "outcome":{"refused":{"refusal":"cursor_expired"}}}))
                .await;
        };
        let (read, ()) = tokio::join!(connection.older(&mut view, &|_| false), host);
        assert!(matches!(read, Err(Error::Refused(_))));
        assert_eq!(texts(&view), ["four", "five"]);
        assert!(!view.loading_older());
    }

    #[tokio::test(start_paused = true)]
    async fn the_command_line_resyncs_a_gap_once_on_the_same_connection() {
        let (mut connection, mut peer) = connect().await;
        let first = snapshot(1, "ab", 0);
        let mut view = attach(&mut connection, &mut peer, first).await;
        let host = async {
            // Two deltas past a gap ask once, and once it is answered the
            // next gap may ask again.
            for deltas in [vec![5, 6], vec![9]] {
                for offset in deltas {
                    peer.frame(&stream(1, offset, "x")).await;
                }
                let resync = peer.read().await.unwrap();
                assert_eq!(resync["op"]["intent"]["kind"], "resync_transcript");
                let accepted = json!({"answer":"accepted","duplicate":false});
                peer.answer(&resync, accepted).await;
                peer.frame(&snapshot(1, "abcdefg", 0)).await;
            }
            peer.frame(&busy(6, false)).await;
            assert!(peer.read().await.is_none(), "a third request");
        };
        let client = async {
            let ended = connection.wait(&mut view, None, None, &mut |_| {}).await;
            assert!(ended.is_ok());
            drop(connection);
            assert_eq!(texts(&view), ["abcdefg"]);
        };
        tokio::join!(host, client);
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_dropped_while_its_request_waits_to_go_out_blocks_no_later_one() {
        let (mut connection, mut peer) = connect().await;
        let first = snapshot(5, "five", 1);
        let mut view = attach(&mut connection, &mut peer, first).await;
        stall(&connection.requests).await;
        let older = connection.older(&mut view, &|_| false);
        assert!(tokio::time::timeout(SECOND, older).await.is_err());
        peer.frame(&stream(5, 9, "x")).await;
        let soon = Some(Instant::now() + SECOND);
        let ended = connection.wait(&mut view, None, soon, &mut |_| {}).await;
        assert_eq!(ended.unwrap().outcome, Outcome::Deadline);

        let host = async {
            assert_eq!(peer.read().await.unwrap()["frame"], "blob");
            let request = peer.read().await.unwrap();
            assert_eq!(request["op"]["op"], "older_history");
            peer.answer(&request, json!({"answer":"history_started"}))
                .await;
            let id = request["id"].as_u64().unwrap();
            peer.frame(&history(id, 0, true, 0, &[(4, "four")])).await;
            let resync = peer.read().await.unwrap();
            assert_eq!(resync["op"]["intent"]["kind"], "resync_transcript");
            peer.frame(&busy(6, false)).await;
        };
        let client = async {
            connection.older(&mut view, &|_| false).await.unwrap();
            assert_eq!(texts(&view), ["four", "five"]);
            let later = Some(Instant::now() + 15 * SECOND);
            let ended = connection.wait(&mut view, None, later, &mut |_| {}).await;
            assert_ne!(ended.unwrap().outcome, Outcome::Deadline);
        };
        let both = async { tokio::join!(host, client) };
        tokio::time::timeout(PING_INTERVAL, both).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_page_of_a_call_dropped_during_its_write_is_not_taken_for_the_next() {
        // The request itself stalls: the socket takes only its first bytes.
        let (near, far) = tokio::io::duplex(16);
        let (mut connection, mut peer) = connect_over(Box::new(near), far).await;
        let first = snapshot(5, "five", 4);
        let mut view = attach(&mut connection, &mut peer, first).await;
        let older = connection.older(&mut view, &|_| false);
        assert!(tokio::time::timeout(SECOND, older).await.is_err());

        // Meanwhile the view moves on to rows that page does not join.
        let soon = Some(Instant::now() + SECOND);
        let moved = snapshot(20, "twenty", 19);
        let mut ignore = |_: &View| {};
        let wait = connection.wait(&mut view, None, soon, &mut ignore);
        let (ended, ()) = tokio::join!(wait, peer.frame(&moved));
        assert_eq!(ended.unwrap().outcome, Outcome::Deadline);
        assert_eq!(texts(&view), ["twenty"]);

        let host = async {
            let mut ids = Vec::new();
            for cursor in ["before 5", "before 20"] {
                let request = peer.read().await.unwrap();
                assert_eq!(request["op"]["cursor"], cursor);
                peer.answer(&request, json!({"answer":"history_started"}))
                    .await;
                ids.push(request["id"].as_u64().unwrap());
            }
            for (id, row) in [(ids[0], (4, "four")), (ids[1], (19, "nineteen"))] {
                peer.frame(&history(id, 0, true, 0, &[row])).await;
            }
        };
        let (read, ()) = tokio::join!(connection.older(&mut view, &|_| false), host);
        read.unwrap();
        assert_eq!(texts(&view), ["nineteen", "twenty"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_cursor_of_an_earlier_attachment_is_not_sent_again() {
        let (mut connection, mut peer) = connect().await;
        let first = sent(newest(1, 4, &[(5, "five"), (6, "six")]));
        let mut view = attach(&mut connection, &mut peer, first).await;
        view.attached_again(1);
        peer.frame(&sent(newest(2, 5, &[(6, "six"), (7, "seven")])))
            .await;
        let soon = Some(Instant::now() + SECOND);
        let ended = connection.wait(&mut view, None, soon, &mut |_| {}).await;
        assert_eq!(ended.unwrap().outcome, Outcome::Deadline);

        let host = async {
            let request = peer.read().await.unwrap();
            assert_eq!(request["op"]["cursor"], "before 5");
            peer.send(json!({"frame":"response","id":request["id"],
                "outcome":{"refused":{"refusal":"cursor_expired"}}}))
                .await;
            let request = peer.read().await.unwrap();
            assert_eq!(request["op"]["cursor"], "before 6");
            peer.answer(&request, json!({"answer":"history_started"}))
                .await;
            let id = request["id"].as_u64().unwrap();
            peer.frame(&history(id, 0, true, 0, &[(4, "four"), (5, "five")]))
                .await;
        };
        let client = async {
            let refused = connection.older(&mut view, &|_| false).await;
            assert!(matches!(refused, Err(Error::Refused(_))));
            connection.older(&mut view, &|_| false).await.unwrap();
        };
        tokio::join!(client, host);
        assert_eq!(texts(&view), ["four", "five", "six", "seven"]);
    }

    /// Plays the host after a gap until `asked` resyncs came, `respond`
    /// answering each, then ends the wait after `rest`. When each was asked.
    async fn resyncs(
        asked: usize,
        rest: Duration,
        respond: impl AsyncFn(&mut Peer, usize, &Value),
    ) -> Vec<u64> {
        let (mut connection, mut peer) = connect().await;
        let first = snapshot(1, "ab", 0);
        let mut view = attach(&mut connection, &mut peer, first).await;
        let start = Instant::now();
        let mut times = Vec::new();
        let host = async {
            // The only message of the host's own: from here on it is silent.
            peer.frame(&stream(1, 9, "x")).await;
            let mut end = start + Duration::from_secs(1_000);
            while let Ok(message) = timeout_at(end, peer.read()).await {
                let message = message.unwrap();
                if message["op"]["op"] == "ping" {
                    peer.answer(&message, json!({"answer":"pong"})).await;
                    continue;
                }
                assert_eq!(message["op"]["intent"]["kind"], "resync_transcript");
                times.push(start.elapsed().as_secs());
                respond(&mut peer, times.len(), &message).await;
                if times.len() == asked {
                    end = Instant::now() + rest;
                }
            }
            peer.frame(&busy(6, false)).await;
        };
        let progress = &mut |_: &View| {};
        let wait = connection.wait(&mut view, None, None, progress);
        let (ended, ()) = tokio::join!(wait, host);
        assert!(ended.is_ok());
        times
    }

    const REST: Duration = Duration::from_secs(300);

    #[tokio::test(start_paused = true)]
    async fn a_refused_resync_is_asked_for_again_after_ten_silent_seconds() {
        // Messages during the wait do not put the next one off either.
        for messages in [0, 9] {
            let times = resyncs(4, REST, async |peer, count, message| {
                if count == 4 {
                    let accepted = json!({"answer":"accepted","duplicate":false});
                    peer.answer(message, accepted).await;
                    peer.frame(&snapshot(1, "abcdefghi", 0)).await;
                    return;
                }
                let refused = json!({"refused":{"refusal":"unknown_node"}});
                peer.send(json!({"frame":"response","id":message["id"],"outcome":refused}))
                    .await;
                for _ in 0..messages {
                    tokio::time::sleep(SECOND).await;
                    peer.frame(&stream(1, 9, "x")).await;
                }
            })
            .await;
            assert_eq!(times, [0, 10, 20, 30]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_resync_runs_out_and_is_asked_for_again_in_silence() {
        let times = resyncs(3, Duration::from_secs(1), async |_, _, _| {}).await;
        assert_eq!(times, [0, 70, 140]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_resync_with_an_unreadable_snapshot_is_the_last_until_a_readable_one() {
        let times = resyncs(1, REST, async |peer, _, message| {
            let accepted = json!({"answer":"accepted","duplicate":false});
            peer.answer(message, accepted).await;
            peer.send(json!({"frame":"snapshot","attachment":1})).await;
            for _ in 0..20 {
                peer.frame(&stream(1, 9, "x")).await;
            }
        })
        .await;
        assert_eq!(times, [0]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_welcome_fails_the_open_at_once() {
        let (near, far) = tokio::io::duplex(1 << 16);
        let start = Instant::now();
        let news = json!({"frame":"welcome","proto":14,"news":1});
        let (connection, _peer) = open_over(Box::new(near), far, news).await;
        assert!(matches!(connection, Err(Error::Decode(_))));
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_first_page_fails_the_attach_at_once() {
        let (mut connection, mut peer) = connect().await;
        let start = Instant::now();
        let host = async {
            peer.attached().await;
            peer.send(json!({"frame":"news"})).await;
            peer.send(json!({"frame":"snapshot","attachment":1})).await;
        };
        let node = node();
        let (view, ()) = tokio::join!(connection.attach(&node), host);
        assert!(matches!(view, Err(Error::Decode(_))));
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_page_that_fails_is_asked_for_again_and_not_mistaken() {
        let (mut connection, mut peer) = connect().await;
        let first = snapshot(20, "twenty", 19);
        let mut view = attach(&mut connection, &mut peer, first).await;
        let start = Instant::now();
        let host = async {
            let mut ids = Vec::new();
            while ids.len() < 3 {
                let request = peer.read().await.unwrap();
                if request["op"]["op"] == "ping" {
                    peer.answer(&request, json!({"answer":"pong"})).await;
                    continue;
                }
                assert_eq!(request["op"]["cursor"], "before 20");
                let id = request["id"].as_u64().unwrap();
                peer.answer(&request, json!({"answer":"history_started"}))
                    .await;
                if ids.is_empty() {
                    let page = json!({"frame":"history_page","attachment":1,"id":id});
                    peer.send(page).await;
                }
                ids.push(id);
            }
            // A message that is no page does not end the wait for one, and the
            // page of the second request comes after the third.
            peer.send(json!({"frame":"news"})).await;
            peer.send(json!({"frame":"event","attachment":1,"seq":2,"news":1}))
                .await;
            for (id, row) in [(ids[1], (9, "nine")), (ids[2], (19, "nineteen"))] {
                peer.frame(&history(id, 0, true, 0, &[row])).await;
            }
        };
        let client = async {
            let unreadable = connection.older(&mut view, &|_| false).await;
            assert!(matches!(unreadable, Err(Error::Decode(_))));
            assert_eq!(start.elapsed(), Duration::ZERO);
            // A caller that stops waiting for the page keeps its request.
            let older = connection.older(&mut view, &|_| false);
            assert!(tokio::time::timeout(PING_INTERVAL, older).await.is_err());
            let missing = connection.older(&mut view, &|_| false).await;
            assert!(matches!(missing, Err(Error::Timeout(_))));
            connection.older(&mut view, &|_| false).await.unwrap();
        };
        tokio::join!(client, host);
        assert_eq!(texts(&view), ["nineteen", "twenty"]);
    }

    /// Takes the next request, which must be `op`.
    async fn asked(peer: &mut Peer, op: &str) -> Value {
        let request = peer.read().await.unwrap();
        assert_eq!(request["op"]["op"], op, "{request}");
        request
    }

    /// Takes a prompt or a queue edit, which must be on `attachment`.
    async fn accept(peer: &mut Peer, attachment: u64) -> Value {
        let request = asked(peer, "intent").await;
        assert_eq!(request["op"]["attachment"], attachment, "{request}");
        let accepted = json!({"answer":"accepted","duplicate":false});
        peer.answer(&request, accepted).await;
        request
    }

    /// Sends a prompt and waits a minute at most for its turn to end, on a host
    /// that serves `caps` and then does `then` with the prompt's id.
    async fn outcome(
        caps: &[&str],
        then: impl AsyncFnOnce(&mut Peer, String),
    ) -> (Outcome, Duration) {
        let (outcome, waited, _) = outcome_and_view(caps, 0, then).await;
        (outcome.unwrap(), waited)
    }

    /// [`outcome`], and the view as it left it. The caller itself reads the
    /// first `held` frames that come after the prompt, before it waits.
    async fn outcome_and_view(
        caps: &[&str],
        held: usize,
        then: impl AsyncFnOnce(&mut Peer, String),
    ) -> (Result<Outcome>, Duration, View) {
        let welcome = json!({"frame":"welcome","proto":14,"binary_id":"host",
            "extension":null,"host_generation":1,"state_key":"k","caps":caps});
        let (near, far) = tokio::io::duplex(1 << 16);
        let (connection, mut peer) = open_over(Box::new(near), far, welcome).await;
        let mut connection = connection.unwrap();
        let first = snapshot(1, "hello", 0);
        let mut view = attach(&mut connection, &mut peer, first).await;
        let host = async {
            let request = accept(&mut peer, 1).await;
            assert_eq!(request["op"]["intent"]["kind"], "prompt");
            let id = request["op"]["client_id"].as_str().unwrap();
            then(&mut peer, id.to_owned()).await;
            loop {
                let ping = asked(&mut peer, "ping").await;
                peer.answer(&ping, json!({"answer":"pong"})).await;
            }
        };
        let client = async {
            let sent = connection.submit(&mut view, Mode::Prompt, "go on".into(), Vec::new());
            let sent = Some((sent.await.unwrap(), Until::Ended));
            for _ in 0..held {
                view.apply(&connection.next().await.unwrap());
            }
            let start = Instant::now();
            let end = Some(start + Duration::from_secs(60));
            let ended = connection.wait(&mut view, sent, end, &mut |_| {}).await;
            (ended.map(|ended| ended.outcome), start.elapsed(), view)
        };
        // A wait that ends too early leaves the host with more to say.
        tokio::select! {
            ended = client => ended,
            () = host => unreachable!("the host serves until the wait ends"),
        }
    }

    fn turn(seq: u64, id: &str, phase: TurnPhase) -> HostFrame {
        let turn = SessionObservation::TurnLifecycle(TurnLifecycle {
            turn_id: id.into(),
            phase,
            model_error_kind: None,
            http_status: None,
            usage_limit: None,
        });
        event(seq, v14::Observation::unchanged(turn).unwrap())
    }

    fn ended(phase: TurnPhase, seen: bool) -> Outcome {
        Outcome::Ended {
            phase,
            model_error_kind: None,
            seen,
        }
    }

    /// Makes the row at `at` of `items` the prompt `id`, of turn `t1`.
    fn prompt(items: &mut [v14::PageItem], at: usize, id: &str) {
        items[at].row.0 = TranscriptRow::user("go on");
        items[at].origin = v14::RowOrigin::message(id);
        items[at].turn = Some("t1".into());
    }

    /// The queue that holds the prompt `id`, or nothing.
    fn queue(seq: u64, id: Option<&str>) -> HostFrame {
        let item = |id| json!({"id":id,"revision":1,"rejected":false,"text":"go on","images":[]});
        let items: Vec<_> = id.map(item).into_iter().collect();
        let queue = json!({"items":items,"drain":"live_auto_drain"});
        let queue = json!({"kind":"queue_snapshot","body":queue});
        let queue = serde_json::from_value(queue).unwrap();
        event(seq, v14::Observation::Draft(queue))
    }

    async fn refuse(peer: &mut Peer, request: &Value) {
        let refused = json!({"refused":{"refusal":"cursor_expired"}});
        peer.send(json!({"frame":"response","id":request["id"],"outcome":refused}))
            .await;
    }

    /// The host sends one page and one end when the turns of two devices ended
    /// between two of its reads: that of the later turn.
    #[tokio::test(start_paused = true)]
    async fn a_turn_that_ended_with_a_later_one_ends_its_wait() {
        let caps = &[v14::ROW_ORIGINS];
        let (outcome, waited, view) = outcome_and_view(caps, 0, async |peer, id| {
            let rows = [(1, "hello"), (2, "go on"), (3, "done"), (4, "go on")];
            let mut page = newest(4, 0, &rows);
            let other = "00000000-0000-4000-8000-000000000001";
            for (at, id, turn) in [(1, id.as_str(), "t1"), (3, other, "t2")] {
                page.items[at].row.0 = TranscriptRow::user("go on");
                page.items[at].origin = v14::RowOrigin::message(id);
                page.items[at].turn = Some(turn.into());
            }
            peer.frame(&sent(page)).await;
            peer.frame(&turn(2, "t2", TurnPhase::Failed)).await;
        })
        .await;
        let done = ended(TurnPhase::Completed, false);
        assert_eq!((outcome.unwrap(), waited), (done, Duration::ZERO));
        assert_eq!(texts(&view), ["hello", "go on", "done", "go on"]);
    }

    /// A wait can begin on a view that already holds its prompt, and that
    /// says that the session is idle from before the prompt or from after it.
    #[tokio::test(start_paused = true)]
    async fn a_wait_begins_with_what_the_view_holds() {
        let running = (ended(TurnPhase::Failed, true), Duration::from_secs(5));
        let over = (ended(TurnPhase::Failed, true), Duration::ZERO);
        // Up to the page with the prompt, that it runs, and that it is over. The
        // host answers no request: the view reaches back far enough each time.
        for (held, expected) in [(0, &running), (3, &running), (5, &running), (8, &over)] {
            let caps = &[v14::ROW_ORIGINS];
            let (outcome, waited, _) = outcome_and_view(caps, held, async |peer, id| {
                let mut page = newest(3, 2, &[(2, "go on"), (3, "half")]);
                prompt(&mut page.items, 0, &id);
                let mut last = page.clone();
                last.revision.revision = 4;
                last.items[1].row.0 = TranscriptRow::Interrupted;
                page.items.truncate(1);
                peer.frame(&sent(newest(2, 1, &[(1, "hello")]))).await;
                peer.frame(&busy(2, false)).await;
                peer.frame(&sent(page)).await;
                peer.frame(&turn(3, "t1", TurnPhase::Admitted)).await;
                peer.frame(&busy(4, true)).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
                peer.frame(&sent(last)).await;
                peer.frame(&turn(5, "t1", TurnPhase::Failed)).await;
                peer.frame(&busy(6, false)).await;
            })
            .await;
            assert_eq!((outcome.unwrap(), waited), *expected, "{held}");
        }
    }

    /// The newest page of a long turn starts behind its prompt and shares no
    /// row with the page before, so it replaces it.
    #[tokio::test(start_paused = true)]
    async fn a_turn_too_long_for_a_page_still_ends_its_wait() {
        // Its own end, a later turn's, or only that the session is idle. Its own
        // is known also when the rows before the page cannot be read. No page
        // need have shown the prompt, and all can have come before the wait.
        let ends = [Some("t1"), Some("t2"), None];
        for (end, lost, shown, held) in (ends.into_iter())
            .flat_map(|end| [(true, 0), (false, 0), (false, 3)].map(|(s, h)| (end, false, s, h)))
            .chain([(Some("t1"), true, true, 0)])
        {
            let caps = &[v14::ROW_ORIGINS];
            let (outcome, waited, view) = outcome_and_view(caps, held, async |peer, id| {
                if shown {
                    let mut page = newest(2, 0, &[(1, "hello"), (2, "go on")]);
                    prompt(&mut page.items, 1, &id);
                    peer.frame(&sent(page)).await;
                } else {
                    peer.frame(&busy(2, false)).await;
                }
                let page = newest(3, 3, &[(4, "more"), (5, "done")]);
                peer.frame(&sent(page)).await;
                if let Some(end) = end {
                    peer.frame(&turn(2, end, TurnPhase::Failed)).await;
                } else {
                    peer.frame(&busy(2, false)).await;
                }
                let request = asked(peer, "older_history").await;
                if lost {
                    refuse(peer, &request).await;
                    return;
                }
                peer.answer(&request, json!({"answer":"history_started"}))
                    .await;
                let page = request["id"].as_u64().unwrap();
                let rows = [(1, "hello"), (2, "go on"), (3, "half")];
                let mut older = history(page, 0, true, 0, &rows);
                if let HostFrame::Draft(frame) = &mut older
                    && let v14::HostFrameV14::HistoryPage { items, .. } = &mut **frame
                {
                    prompt(items, 1, &id);
                    // What only a row before the page tells.
                    items[2].row.0 = TranscriptRow::Interrupted;
                }
                peer.frame(&older).await;
            })
            .await;
            let own = end == Some("t1");
            let case = (end, shown, held);
            let ended = if own {
                ended(TurnPhase::Failed, true)
            } else {
                ended(TurnPhase::Cancelled, false)
            };
            assert_eq!(
                (outcome.unwrap(), waited),
                (ended, Duration::ZERO),
                "{case:?}"
            );
            assert_eq!(view.rows().count(), if lost { 2 } else { 5 }, "{case:?}");
        }
    }

    /// A page that cannot be read ends a wait only when nothing more is to
    /// come of the prompt.
    #[tokio::test(start_paused = true)]
    async fn a_refused_read_back_ends_only_an_idle_wait() {
        // The session runs, is idle, or is idle until the prompt's row comes
        // before the refusal does.
        for (running, comes) in [(true, false), (false, false), (false, true)] {
            let caps = &[v14::ROW_ORIGINS];
            let (outcome, waited, _) = outcome_and_view(caps, 3, async |peer, id| {
                let mut page = newest(3, 4, &[(5, "go on"), (6, "done")]);
                prompt(&mut page.items, 0, &id);
                peer.frame(&sent(newest(2, 3, &[(4, "theirs")]))).await;
                peer.frame(&queue(2, None)).await;
                peer.frame(&busy(3, running)).await;
                let request = asked(peer, "older_history").await;
                if comes {
                    peer.frame(&sent(page.clone())).await;
                }
                refuse(peer, &request).await;
                if !running && !comes {
                    return;
                }
                // It is not asked for again before a turn ends.
                peer.frame(&queue(4, None)).await;
                let end = Instant::now() + Duration::from_secs(5);
                let silent = timeout_at(end, peer.read()).await;
                assert!(silent.is_err(), "{silent:?}");
                peer.frame(&sent(page)).await;
                peer.frame(&busy(5, false)).await;
            })
            .await;
            let case = (running, comes);
            if running || comes {
                let done = (ended(TurnPhase::Completed, false), Duration::from_secs(5));
                assert_eq!((outcome.unwrap(), waited), done, "{case:?}");
            } else {
                assert!(matches!(outcome, Err(Error::Refused(_))), "{outcome:?}");
                assert_eq!(waited, Duration::ZERO);
            }
        }
    }

    /// The turn before ends, or the session is idle after it, and the prompt's
    /// own turn begins while the rows before the page are read.
    #[tokio::test(start_paused = true)]
    async fn what_comes_during_a_read_back_is_told_from_what_came_before() {
        for idle in [true, false] {
            // What comes meanwhile: the prompt's row, that its turn runs, how
            // it ends, and the end of the next one.
            for during in 1..=4 {
                let caps = &[v14::ROW_ORIGINS];
                let (outcome, waited, _) = outcome_and_view(caps, 0, async |peer, id| {
                    peer.frame(&sent(newest(3, 3, &[(4, "theirs")]))).await;
                    if idle {
                        peer.frame(&busy(2, false)).await;
                    } else {
                        peer.frame(&turn(2, "t0", TurnPhase::Completed)).await;
                    }
                    let request = asked(peer, "older_history").await;
                    let mut page = newest(4, 3, &[(4, "theirs"), (5, "go on"), (6, "half")]);
                    prompt(&mut page.items, 1, &id);
                    let mut later = page.clone();
                    later.revision.revision = 5;
                    later
                        .items
                        .push(newest(5, 0, &[(7, "next")]).items.remove(0));
                    later.items[3].row.0 = TranscriptRow::user("next");
                    let steps = [
                        vec![sent(page)],
                        vec![turn(3, "t1", TurnPhase::Admitted), busy(4, true)],
                        vec![turn(5, "t1", TurnPhase::Failed)],
                        vec![sent(later), turn(6, "t2", TurnPhase::Completed)],
                    ];
                    for frame in steps[..during].iter().flatten() {
                        peer.frame(frame).await;
                    }
                    let started = json!({"answer":"history_started"});
                    peer.answer(&request, started).await;
                    let page = request["id"].as_u64().unwrap();
                    let rows = [(1, "hello"), (2, "old"), (3, "answer")];
                    peer.frame(&history(page, 0, true, 0, &rows)).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    for frame in steps[during..].iter().take(3 - during.min(3)).flatten() {
                        peer.frame(frame).await;
                    }
                })
                .await;
                let waited = waited.as_secs();
                let failed = (
                    ended(TurnPhase::Failed, true),
                    if during < 3 { 5 } else { 0 },
                );
                assert_eq!((outcome.unwrap(), waited), failed, "{idle} {during}");
            }
        }
    }

    /// A queued prompt has no row to read back to, however often the session is
    /// idle. Once it left the queue its row can be behind the page.
    #[tokio::test(start_paused = true)]
    async fn a_read_back_waits_until_the_prompt_left_the_queue() {
        let caps = &[v14::ROW_ORIGINS];
        let (outcome, waited, _) = outcome_and_view(caps, 0, async |peer, id| {
            peer.frame(&queue(2, Some(&id))).await;
            peer.frame(&sent(newest(3, 3, &[(4, "theirs")]))).await;
            for seq in 3..13 {
                peer.frame(&busy(seq, false)).await;
            }
            let silent = timeout_at(Instant::now() + SECOND, peer.read()).await;
            assert!(silent.is_err(), "{silent:?}");
            // Its turn began and ended unseen, and the queue comes last.
            peer.frame(&sent(newest(5, 6, &[(7, "done")]))).await;
            peer.frame(&busy(13, false)).await;
            peer.frame(&queue(14, None)).await;
            let request = asked(peer, "older_history").await;
            let started = json!({"answer":"history_started"});
            peer.answer(&request, started).await;
            let page = request["id"].as_u64().unwrap();
            let rows = [(1, "hello"), (5, "go on"), (6, "more")];
            let mut older = history(page, 0, true, 0, &rows);
            if let HostFrame::Draft(frame) = &mut older
                && let v14::HostFrameV14::HistoryPage { items, .. } = &mut **frame
            {
                prompt(items, 1, &id);
            }
            peer.frame(&older).await;
        })
        .await;
        let done = (ended(TurnPhase::Completed, false), SECOND);
        assert_eq!((outcome.unwrap(), waited), done);
    }

    /// The rows of the last turn are read back to its prompt while the next one
    /// begins, after a wait for the session and on a session found idle.
    #[tokio::test(start_paused = true)]
    async fn a_turn_that_begins_during_a_read_back_is_not_the_last_one() {
        for wait in [true, false] {
            let (mut connection, mut peer) = connect().await;
            let first = snapshot(4, "done", 3);
            let mut view = attach(&mut connection, &mut peer, first).await;
            if !wait {
                view.apply(&busy(2, false));
            }
            let host = async {
                if wait {
                    peer.frame(&busy(3, false)).await;
                }
                let request = asked(&mut peer, "older_history").await;
                let mut page = newest(4, 3, &[(4, "done"), (5, "next"), (6, "half")]);
                page.items[1].row.0 = TranscriptRow::user("next");
                peer.frame(&sent(page)).await;
                peer.frame(&turn(4, "t2", TurnPhase::Admitted)).await;
                peer.frame(&busy(5, true)).await;
                let started = json!({"answer":"history_started"});
                peer.answer(&request, started.clone()).await;
                let page = request["id"].as_u64().unwrap();
                peer.frame(&history(page, 0, true, 2, &[(3, "half")])).await;
                let request = asked(&mut peer, "older_history").await;
                peer.answer(&request, started).await;
                let page = request["id"].as_u64().unwrap();
                let mut older = history(page, 0, true, 0, &[(1, "go on"), (2, "stopped")]);
                if let HostFrame::Draft(frame) = &mut older
                    && let v14::HostFrameV14::HistoryPage { items, .. } = &mut **frame
                {
                    prompt(items, 0, "");
                    items[1].row.0 = TranscriptRow::Interrupted;
                }
                peer.frame(&older).await;
            };
            let client = async {
                if wait {
                    let end = Some(Instant::now() + SECOND);
                    connection.wait(&mut view, None, end, &mut |_| {}).await
                } else {
                    connection.last_turn(&mut view).await
                }
            };
            let (last, ()) = tokio::join!(client, host);
            let last = last.unwrap();
            assert_eq!(last.outcome, ended(TurnPhase::Cancelled, false), "{wait}");
            let rows = view.turn(last.start).len();
            assert_eq!((rows, view.busy), (4, Some(true)), "{wait}");
        }
    }

    /// The rows of the turn that ended came in a page the client cannot read. A
    /// later one does not make an earlier turn's answer its own.
    #[tokio::test(start_paused = true)]
    async fn a_turn_whose_rows_were_unreadable_has_no_answer() {
        let (mut connection, mut peer) = connect().await;
        let first = snapshot(4, "done", 3);
        let mut view = attach(&mut connection, &mut peer, first).await;
        let host = async {
            peer.send(json!({"frame":"snapshot","attachment":1})).await;
            peer.frame(&turn(2, "t2", TurnPhase::Failed)).await;
            peer.frame(&busy(3, false)).await;
            let request = asked(&mut peer, "older_history").await;
            let rows = [(4, "done"), (5, "next"), (6, "half")];
            peer.frame(&sent(newest(5, 3, &rows))).await;
            let started = json!({"answer":"history_started"});
            peer.answer(&request, started).await;
            let page = request["id"].as_u64().unwrap();
            let mut older = history(page, 0, true, 0, &[(1, "go on"), (2, "old")]);
            if let HostFrame::Draft(frame) = &mut older
                && let v14::HostFrameV14::HistoryPage { items, .. } = &mut **frame
            {
                prompt(items, 0, "");
            }
            peer.frame(&older).await;
            std::future::pending::<()>().await;
        };
        let client = async {
            let end = Some(Instant::now() + SECOND);
            let last = connection.wait(&mut view, None, end, &mut |_| {}).await;
            let last = last.unwrap();
            let settled = connection.settle(&mut view, &last).await;
            (last.outcome, settled.text, settled.unread.is_some())
        };
        let told = tokio::select! {
            told = client => told,
            () = host => unreachable!("the host serves until the wait ends"),
        };
        assert_eq!(told, (ended(TurnPhase::Failed, true), None, true));
    }

    /// The rows of a known turn were dropped with its prompt's: a later page
    /// shares none with them, and the one before cannot be read. So too for a
    /// wait that sent nothing.
    #[tokio::test(start_paused = true)]
    async fn a_turn_whose_rows_are_gone_has_no_other_turns_answer() {
        for (later, sends) in [None, Some(6), Some(7)]
            .into_iter()
            .flat_map(|later| [(later, true), (later, false)])
        {
            let welcome = json!({"frame":"welcome","proto":14,"binary_id":"host","extension":null,
                "host_generation":1,"state_key":"k","caps":[v14::ROW_ORIGINS]});
            let (near, far) = tokio::io::duplex(1 << 16);
            let (connection, mut peer) = open_over(Box::new(near), far, welcome).await;
            let mut connection = connection.unwrap();
            let first = snapshot(1, "hello", 0);
            let mut view = attach(&mut connection, &mut peer, first).await;
            let host = async {
                let mut id = "00000000-0000-4000-8000-000000000001".to_owned();
                if sends {
                    let request = accept(&mut peer, 1).await;
                    request["op"]["client_id"]
                        .as_str()
                        .unwrap()
                        .clone_into(&mut id);
                }
                let mut page = newest(2, 0, &[(1, "hello"), (2, "go on")]);
                prompt(&mut page.items, 1, &id);
                peer.frame(&sent(page)).await;
                peer.frame(&snapshot(5, "mine", 4)).await;
                peer.frame(&turn(3, "t1", TurnPhase::Completed)).await;
                if !sends {
                    peer.frame(&busy(4, false)).await;
                }
                let request = asked(&mut peer, "older_history").await;
                if let Some(from) = later {
                    // All of the next turn, or its end only.
                    let mut page = newest(6, 5, &[(6, "next"), (7, "theirs")]);
                    page.items[0].row.0 = TranscriptRow::user("next");
                    page.items.retain(|item| item.key.anchor >= from);
                    peer.frame(&sent(page)).await;
                    peer.frame(&turn(5, "t2", TurnPhase::Failed)).await;
                }
                refuse(&mut peer, &request).await;
                std::future::pending::<()>().await;
            };
            let client = async {
                let end = Some(Instant::now() + SECOND);
                let mut sent = None;
                if sends {
                    let draft = "go on".into();
                    let told = connection.submit(&mut view, Mode::Prompt, draft, Vec::new());
                    sent = Some((told.await.unwrap(), Until::Ended));
                }
                let last = connection.wait(&mut view, sent, end, &mut |_| {}).await;
                let last = last.unwrap();
                let settled = connection.settle(&mut view, &last).await;
                let rows = settled.rows.len();
                (last.outcome, settled.text, settled.unread.is_some(), rows)
            };
            let told = tokio::select! {
                told = client => told,
                () = host => unreachable!("the host serves until the wait ends"),
            };
            let done = ended(TurnPhase::Completed, true);
            let expected = match later {
                None => (done, Some("mine".to_owned()), false, 1),
                Some(_) => (done, None, true, 0),
            };
            assert_eq!(told, expected, "{later:?} {sends}");
        }
    }

    /// The refusal comes right after a message that the client cannot read.
    #[tokio::test(start_paused = true)]
    async fn a_message_that_cannot_be_read_does_not_hold_a_refusal_up() {
        let caps = &[v14::ROW_ORIGINS];
        let (outcome, waited, _) = outcome_and_view(caps, 0, async |peer, _| {
            peer.frame(&sent(newest(2, 3, &[(4, "theirs")]))).await;
            peer.frame(&busy(2, false)).await;
            let request = asked(peer, "older_history").await;
            peer.send(json!({"frame":"event","attachment":1,"seq":3,"news":1}))
                .await;
            refuse(peer, &request).await;
        })
        .await;
        assert!(matches!(outcome, Err(Error::Refused(_))), "{outcome:?}");
        assert_eq!(waited, Duration::ZERO);
    }

    /// What becomes of a prompt that another device queued behind the turn
    /// `t0`, as an idle wait is told of it.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Told {
        /// The queue is empty before the prompt's turn shows.
        Before,
        /// Only once that turn is over.
        After,
        /// So too, and the host never says that the session was busy.
        Unseen,
        /// The prompt's row is behind the page.
        Behind,
        /// The host names no row, so the prompt has its whole grace.
        Unnamed,
        /// The prompt cannot start for a while, and says so.
        Waits,
        Refused,
        /// Deleted once `t0` was over, or long before.
        Deleted,
        DeletedBefore,
        /// `t0` failed, and the host holds the queue.
        Held,
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_wait_follows_a_queued_prompt_as_far_as_the_host_tells() {
        use Told::*;
        let its = "00000000-0000-4000-8000-000000000002";
        for (told, at, answer) in [
            (Before, 2, "new"),
            (After, 1, "new"),
            (Unseen, 1, "new"),
            (Behind, 1, "new"),
            (Unnamed, 6, "new"),
            (Waits, 21, "new"),
            (Refused, 0, "old"),
            (Deleted, 5, "old"),
            (DeletedBefore, 9, "old"),
            (Held, 0, "old"),
        ] {
            let (mut connection, mut peer) = connect().await;
            let mut first = newest(1, 0, &[(1, "first"), (2, "old")]);
            first.items[0].row.0 = TranscriptRow::user("first");
            let rows = first.items.clone();
            let mut view = attach(&mut connection, &mut peer, sent(first)).await;
            let page = |revision, more: &[(u64, &str)]| {
                let mut page = newest(revision, 0, more);
                page.items.splice(0..0, rows.clone());
                page
            };
            let host = async {
                peer.frame(&queue(2, Some(its))).await;
                if told == DeletedBefore {
                    peer.frame(&queue(3, None)).await;
                    tokio::time::sleep(9 * SECOND).await;
                }
                peer.frame(&turn(3, "t0", TurnPhase::Completed)).await;
                peer.frame(&busy(4, false)).await;
                match told {
                    Before | Deleted => peer.frame(&queue(5, None)).await,
                    Refused => {
                        let mut page = page(2, &[(3, "")]);
                        let why = "prompt was not admitted: busy";
                        page.items[2].row.0 = TranscriptRow::error(NoticeScope::Turn, why);
                        page.items[2].origin = v14::RowOrigin::message(its);
                        peer.frame(&sent(page)).await;
                        peer.frame(&queue(5, None)).await;
                    }
                    Waits => {
                        peer.frame(&queue(5, None)).await;
                        let mut page = page(2, &[(3, "")]);
                        let why = "prompt has not started: the runner is offline";
                        page.items[2].row.0 = TranscriptRow::warning(NoticeScope::Retry, why);
                        peer.frame(&sent(page)).await;
                        tokio::time::sleep(20 * SECOND).await;
                    }
                    Held => {
                        let queue = json!({"kind":"queue_snapshot",
                            "body":{"items":[],"drain":"restored_paused"}});
                        let queue = serde_json::from_value(queue).unwrap();
                        peer.frame(&event(5, v14::Observation::Draft(queue))).await;
                    }
                    _ => {}
                }
                if !matches!(told, Refused | Deleted | DeletedBefore | Held) {
                    if told == Before {
                        tokio::time::sleep(SECOND).await;
                    }
                    let mut page = page(3, &[(5, "go on"), (6, "new")]);
                    prompt(&mut page.items, 2, its);
                    if told == Unnamed {
                        page.items[2].origin = None;
                        page.items[2].turn = None;
                    }
                    if told == Behind {
                        page = newest(3, 5, &[(6, "new")]);
                    }
                    peer.frame(&sent(page)).await;
                    if told != Unseen {
                        peer.frame(&turn(5, "t1", TurnPhase::Admitted)).await;
                        peer.frame(&busy(6, true)).await;
                    }
                    tokio::time::sleep(SECOND).await;
                    peer.frame(&turn(7, "t1", TurnPhase::Completed)).await;
                    if told != Unseen {
                        peer.frame(&busy(8, false)).await;
                    }
                    peer.frame(&queue(9, None)).await;
                }
                if told == Behind {
                    let request = asked(&mut peer, "older_history").await;
                    let started = json!({"answer":"history_started"});
                    peer.answer(&request, started).await;
                    let id = request["id"].as_u64().unwrap();
                    let mut older = history(id, 0, true, 0, &[(1, "first"), (5, "go on")]);
                    if let HostFrame::Draft(frame) = &mut older
                        && let v14::HostFrameV14::HistoryPage { items, .. } = &mut **frame
                    {
                        prompt(items, 1, its);
                    }
                    peer.frame(&older).await;
                }
                loop {
                    let ping = asked(&mut peer, "ping").await;
                    peer.answer(&ping, json!({"answer":"pong"})).await;
                }
            };
            let client = async {
                let start = Instant::now();
                let end = Some(start + 100 * SECOND);
                let last = connection.wait(&mut view, None, end, &mut |_| {}).await;
                let last = last.unwrap();
                let waited = start.elapsed().as_secs();
                let text = connection.settle(&mut view, &last).await.text;
                (last.outcome, waited, text)
            };
            let ended_wait = tokio::select! {
                ended = client => ended,
                () = host => unreachable!("the host serves until the wait ends"),
            };
            let done = ended(TurnPhase::Completed, true);
            assert_eq!(ended_wait, (done, at, Some(answer.to_owned())), "{told:?}");
        }
    }

    /// What comes before the turn of the prompt B that another device queued, on
    /// a host that names no row.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Earlier {
        /// The prompt A leaves the queue first, and its turn outlasts A's grace.
        LongTurn,
        /// A steer joins the turn `t0` while B is queued.
        Steer,
        /// B cannot start for a while. The notice that says so stays.
        Notice,
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_wait_takes_no_unnamed_row_for_a_queued_prompts() {
        use Earlier::*;
        let its = "00000000-0000-4000-8000-000000000002";
        for (earlier, at) in [(LongTurn, 11), (Steer, 5), (Notice, 21)] {
            let (mut connection, mut peer) = connect().await;
            let rows = ["first", "old", "A", "A's", "B", "B's"];
            let rows: Vec<_> = (1..).zip(rows).collect();
            let mut all = newest(1, 0, &rows);
            for (row, text) in [(0, "first"), (2, "A"), (4, "B")] {
                all.items[row].row.0 = TranscriptRow::user(text);
            }
            match earlier {
                LongTurn => {}
                Steer => all.items[2].row.0 = TranscriptRow::steer("A"),
                Notice => {
                    let why = "prompt has not started: the runner is offline";
                    all.items[2].row.0 = TranscriptRow::warning(NoticeScope::Retry, why);
                    all.items.remove(3);
                }
            }
            let page = |rows: usize| {
                let mut page = all.clone();
                page.items.truncate(rows);
                page.revision.revision = rows as u64;
                sent(page)
            };
            let mut view = attach(&mut connection, &mut peer, page(2)).await;
            let host = async {
                if earlier == LongTurn {
                    let a = "00000000-0000-4000-8000-000000000001";
                    peer.frame(&queue(2, Some(a))).await;
                }
                peer.frame(&queue(2, Some(its))).await;
                if earlier == LongTurn {
                    peer.frame(&turn(3, "t0", TurnPhase::Completed)).await;
                    peer.frame(&busy(4, false)).await;
                    peer.frame(&page(3)).await;
                    peer.frame(&turn(5, "t1", TurnPhase::Admitted)).await;
                    peer.frame(&busy(6, true)).await;
                    tokio::time::sleep(6 * SECOND).await;
                }
                if earlier != Notice {
                    peer.frame(&page(4)).await;
                }
                let ended = if earlier == LongTurn { "t1" } else { "t0" };
                peer.frame(&turn(7, ended, TurnPhase::Completed)).await;
                peer.frame(&busy(8, false)).await;
                peer.frame(&queue(9, None)).await;
                if earlier == Notice {
                    peer.frame(&page(3)).await;
                    tokio::time::sleep(19 * SECOND).await;
                }
                tokio::time::sleep(SECOND).await;
                let rows = all.items.len();
                peer.frame(&page(rows - 1)).await;
                peer.frame(&turn(10, "t2", TurnPhase::Admitted)).await;
                peer.frame(&busy(11, true)).await;
                tokio::time::sleep(SECOND).await;
                peer.frame(&page(rows)).await;
                peer.frame(&turn(12, "t2", TurnPhase::Failed)).await;
                peer.frame(&busy(13, false)).await;
                loop {
                    let ping = asked(&mut peer, "ping").await;
                    peer.answer(&ping, json!({"answer":"pong"})).await;
                }
            };
            let client = async {
                let start = Instant::now();
                let end = Some(start + 100 * SECOND);
                let last = connection.wait(&mut view, None, end, &mut |_| {}).await;
                let last = last.unwrap();
                let waited = start.elapsed().as_secs();
                let text = connection.settle(&mut view, &last).await.text;
                (last.outcome, waited, text)
            };
            let told = tokio::select! {
                told = client => told,
                () = host => unreachable!("the host serves until the wait ends"),
            };
            let failed = ended(TurnPhase::Failed, true);
            assert_eq!(told, (failed, at, Some("B's".to_owned())), "{earlier:?}");
        }
    }

    /// The host does not say that another device deleted a queued prompt.
    #[tokio::test(start_paused = true)]
    async fn a_prompt_that_left_the_queue_unseen_is_unknown_in_the_end() {
        let (outcome, waited) = outcome(&[v14::ROW_ORIGINS], async |peer, id| {
            peer.frame(&queue(2, Some(&id))).await;
            peer.frame(&queue(3, None)).await;
        })
        .await;
        assert!(matches!(outcome, Outcome::Unknown(_)), "{outcome:?}");
        assert_eq!(waited, Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn a_host_that_names_no_rows_leaves_the_outcome_unknown() {
        let (outcome, waited) = outcome(&[], async |_, _| {}).await;
        assert!(matches!(outcome, Outcome::Unknown(_)), "{outcome:?}");
        assert_eq!(waited, Duration::ZERO);
    }

    fn on(attachment: u64, frame: &HostFrame) -> Value {
        let mut frame = serde_json::to_value(frame).unwrap();
        frame["attachment"] = json!(attachment);
        frame
    }

    fn verdict(applied: bool) -> HostFrame {
        let id = "one".into();
        let verdict = if applied {
            SessionObservation::QueueEditApplied { id }
        } else {
            SessionObservation::QueueEditRefused { id }
        };
        event(2, v14::Observation::unchanged(verdict).unwrap())
    }

    fn delete() -> SessionIntent {
        SessionIntent::DeleteQueued {
            id: "one".into(),
            revision: 1,
        }
    }

    /// The host's word on an edit is the answer of one that has
    /// [`v14::QUEUE_ANSWERS`], and an event after it of any other.
    #[tokio::test(start_paused = true)]
    async fn a_queue_edit_ends_with_the_word_that_was_agreed_on() {
        let accepted = json!({"ok":{"answer":"accepted","duplicate":false}});
        let refused = |refusal: &str| json!({"refused":{"refusal":refusal}});
        for (caps, outcome, word, done) in [
            (true, accepted.clone(), None, Some(true)),
            (true, refused("queue_item_changed"), None, Some(false)),
            (true, refused("unknown_node"), None, None),
            (false, accepted.clone(), Some(true), Some(true)),
            (false, accepted.clone(), Some(false), Some(false)),
        ] {
            let caps = if caps {
                vec![v14::QUEUE_ANSWERS]
            } else {
                vec![]
            };
            let welcome = json!({"frame":"welcome","proto":14,"binary_id":"host",
                "extension":null,"host_generation":1,"state_key":"k","caps":caps});
            let (near, far) = tokio::io::duplex(1 << 16);
            let (connection, mut peer) = open_over(Box::new(near), far, welcome).await;
            let mut connection = connection.unwrap();
            let mut view = attach(&mut connection, &mut peer, snapshot(1, "hello", 0)).await;
            let host = async {
                let request = asked(&mut peer, "intent").await;
                peer.send(json!({"frame":"response","id":request["id"],"outcome":outcome}))
                    .await;
                if let Some(applied) = word {
                    peer.frame(&verdict(applied)).await;
                }
            };
            let start = Instant::now();
            let edit = connection.edit_queue(&mut view, delete(), "one");
            let (told, ()) = tokio::join!(edit, host);
            assert_eq!(told.ok(), done, "{caps:?} {outcome} {word:?}");
            assert!(start.elapsed() < SECOND);
        }
    }

    /// The word on an edit names only the message, so one that comes late is
    /// not the next edit's.
    #[tokio::test(start_paused = true)]
    async fn a_late_word_on_a_queue_edit_is_not_the_next_ones() {
        for cancelled in [false, true] {
            let (mut connection, mut peer) = connect().await;
            let first = snapshot(1, "hello", 0);
            let mut view = attach(&mut connection, &mut peer, first).await;
            let host = async {
                if cancelled {
                    // Given up before the host answered at all.
                    return Some(asked(&mut peer, "intent").await);
                }
                accept(&mut peer, 1).await;
                for _ in 0..2 {
                    let ping = asked(&mut peer, "ping").await;
                    peer.answer(&ping, json!({"answer":"pong"})).await;
                }
                None
            };
            let edit = connection.edit_queue(&mut view, delete(), "one");
            let left = async {
                if cancelled {
                    assert!(tokio::time::timeout(SECOND, edit).await.is_err());
                } else {
                    assert!(matches!(edit.await, Err(Error::Timeout(_))));
                }
            };
            if let ((), Some(request)) = tokio::join!(left, host) {
                let accepted = json!({"answer":"accepted","duplicate":false});
                peer.answer(&request, accepted).await;
            }
            peer.send(on(1, &verdict(true))).await;

            let host = async {
                peer.attached_as(2).await;
                peer.send(on(2, &snapshot(1, "hello", 0))).await;
                peer.send(on(2, &busy(1, false))).await;
                // After a word in time the attachment serves the next one.
                for applied in [false, true] {
                    accept(&mut peer, 2).await;
                    // The word on the old attachment can come as late as this.
                    peer.send(on(1, &verdict(!applied))).await;
                    peer.send(on(2, &verdict(applied))).await;
                }
            };
            let edits = async {
                for applied in [false, true] {
                    let edit = connection.edit_queue(&mut view, delete(), "one").await;
                    assert_eq!(edit.unwrap(), applied, "cancelled: {cancelled}");
                }
            };
            tokio::join!(edits, host);
        }
    }
}
