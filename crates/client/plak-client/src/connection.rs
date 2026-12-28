//! One authenticated protocol 14 connection over a WebSocket.
//!
//! A task owns the socket and runs the [`Exchange`] over it: it sends for
//! [`Requests`], hands each its answer, and passes every other frame to
//! [`Events`]. [`Connection`] is both halves together. While the task reads,
//! a ping goes out every 20 seconds, as the web client sends it; a ping
//! still unanswered at the next one closes the connection. Either half works
//! without the other; the socket closes when both are gone.

use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};

use futures_util::{SinkExt as _, StreamExt as _};
use plakd_wire_types::v14::{self, HostFrame};
use plakd_wire_types::wire::{self, BlobChunk, Welcome};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::transport::{self, Stream};
use crate::view::Row;
use crate::wire::{Answer, Exchange, PING_INTERVAL, REQUEST_WAIT, Received, WELCOME_WAIT};
use crate::{Error, Host, Result};

/// Unread frames past which the task stops reading, unless a request waits:
/// the host then holds back and coalesces what a slow reader would miss.
const UNREAD: usize = 64;

/// What the task does for a [`Requests`].
enum Command {
    /// Sends a request; its answer goes to the first sender.
    Request(v14::Op, oneshot::Sender<Result<Answer>>, Written),
    /// Sends one blob part.
    Blob(BlobChunk, Written),
    /// Ends the connection for a request that got no answer.
    Unanswered,
}

/// Told once a message is written, or why it never was.
type Written = oneshot::Sender<Result<()>>;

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
    commands: mpsc::UnboundedSender<Command>,
    end: End,
}

impl Requests {
    /// Sends a request and returns once it is written, before its answer.
    pub async fn send(&self, op: v14::Op) -> Result<Pending> {
        let (answered, answer) = oneshot::channel();
        self.write(|written| Command::Request(op, answered, written))
            .await?;
        Ok(Pending {
            answer,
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
    pub async fn whole(&self, attachment: u64, row: &Row) -> Result<Row> {
        crate::view::whole(attachment, row, |op| self.request(op)).await
    }

    /// Sends one blob part, before the request that names it.
    pub(crate) async fn blob(&self, chunk: BlobChunk) -> Result<()> {
        self.write(|written| Command::Blob(chunk, written)).await
    }

    async fn write(&self, command: impl FnOnce(Written) -> Command) -> Result<()> {
        let (written, done) = oneshot::channel();
        // A command the ended task never takes drops `written`.
        let _ = self.commands.send(command(written));
        done.await.unwrap_or_else(|_| Err(self.end.error()))
    }
}

/// A request on its way to its answer. Dropping it discards the answer.
pub struct Pending {
    answer: oneshot::Receiver<Result<Answer>>,
    requests: Requests,
}

impl Pending {
    /// Waits up to [`REQUEST_WAIT`]. A host that leaves a request
    /// unanswered that long is taken for gone, and the connection ends.
    pub async fn answer(self) -> Result<Answer> {
        let Ok(answer) = tokio::time::timeout(REQUEST_WAIT, self.answer).await else {
            let _ = self.requests.commands.send(Command::Unanswered);
            return Err(unanswered());
        };
        answer.unwrap_or_else(|_| Err(self.requests.end.error()))
    }

    /// Whether the host accepted the request, once it answered.
    pub(crate) fn accepted(&mut self) -> Option<bool> {
        match self.answer.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => None,
            answer => Some(matches!(answer, Ok(Ok(_)))),
        }
    }
}

fn unanswered() -> Error {
    Error::Closed("timed out waiting for the host's answer".into())
}

/// The half that receives every frame that answers no request.
pub struct Events {
    frames: mpsc::Receiver<HostFrame>,
    end: End,
}

impl Events {
    /// The next frame, or why the connection ended once every frame that
    /// came before is read.
    pub async fn next(&mut self) -> Result<HostFrame> {
        self.frames.recv().await.ok_or_else(|| self.end.error())
    }
}

/// One open connection.
pub struct Connection {
    pub(crate) requests: Requests,
    events: Events,
    welcome: Welcome,
    host: Host,
    binary_id: String,
    /// A view's resync the host has not answered, by attachment.
    pub(crate) resync: Option<(u64, Pending)>,
}

impl Connection {
    /// Opens `/wire`, sends Hello and waits for Welcome.
    pub async fn open(host: &Host, binary_id: &str) -> Result<Self> {
        Self::over(transport::websocket(host).await?, host, binary_id).await
    }

    async fn over(socket: WebSocketStream<Stream>, host: &Host, binary_id: &str) -> Result<Self> {
        let (exchange, hello) = Exchange::open(binary_id)?;
        let mut link = Link {
            socket,
            exchange,
            unread: VecDeque::new(),
        };
        link.write(hello).await?;
        let first = async {
            loop {
                if let Some(Received::Welcome(welcome)) = link.read().await? {
                    return Ok(welcome);
                }
            }
        };
        let welcome = tokio::time::timeout(WELCOME_WAIT, first)
            .await
            .map_err(|_| Error::Handshake("no welcome within 10 seconds".into()))??;
        let (commands, queue) = mpsc::unbounded_channel();
        let (frames, read) = mpsc::channel(1);
        let end = End::default();
        tokio::spawn(link.run(queue, frames, end.clone()));
        Ok(Self {
            requests: Requests {
                commands,
                end: end.clone(),
            },
            events: Events { frames: read, end },
            welcome,
            host: host.clone(),
            binary_id: binary_id.to_owned(),
            resync: None,
        })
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

    /// The build ID this client sent in Hello.
    pub(crate) fn binary_id(&self) -> &str {
        &self.binary_id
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

    /// The next frame that answers no request.
    pub async fn next(&mut self) -> Result<HostFrame> {
        self.events.next().await
    }
}

/// The socket and the exchange over it, as the task owns them.
struct Link {
    socket: WebSocketStream<Stream>,
    exchange: Exchange<oneshot::Sender<Result<Answer>>>,
    /// Frames [`Events`] has not taken yet.
    unread: VecDeque<HostFrame>,
}

impl Link {
    async fn write(&mut self, text: String) -> Result<()> {
        self.socket
            .send(Message::text(text))
            .await
            .map_err(|error| Error::Socket(error.into()))
    }

    /// Reads one message. Dropping the future loses nothing.
    async fn read(&mut self) -> Result<Option<Received<oneshot::Sender<Result<Answer>>>>> {
        match self.socket.next().await {
            None => Err(Error::Closed("the host closed the socket".into())),
            Some(Err(error)) => Err(Error::Socket(error.into())),
            Some(Ok(Message::Text(text))) => self.exchange.receive(&text),
            Some(Ok(Message::Close(frame))) => Err(Error::Closed(frame.map_or_else(
                || "the host closed the socket".into(),
                |frame| format!("{} {}", u16::from(frame.code), frame.reason),
            ))),
            Some(Ok(_)) => Ok(None),
        }
    }

    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        frames: mpsc::Sender<HostFrame>,
        end: End,
    ) {
        if let Err(error) = self.serve(&mut commands, &frames).await {
            let _ = end.0.set(error);
        }
        // Requests learn the end now, `Events` after the frames before it.
        drop((commands, self.exchange, self.socket));
        for frame in self.unread {
            if frames.send(frame).await.is_err() {
                break;
            }
        }
    }

    /// Serves both halves until the connection fails or both are gone.
    async fn serve(
        &mut self,
        commands: &mut mpsc::UnboundedReceiver<Command>,
        frames: &mpsc::Sender<HostFrame>,
    ) -> Result<()> {
        let start = Instant::now() + PING_INTERVAL;
        let mut keepalive = tokio::time::interval_at(start, PING_INTERVAL);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut requesting = true;
        let mut paused = false;
        loop {
            let reading = self.unread.len() < UNREAD || self.exchange.waiting();
            if reading && paused {
                // A ping's answer may sit behind what was left unread.
                keepalive.reset();
            }
            paused = !reading;
            tokio::select! {
                biased;
                command = commands.recv(), if requesting => match command {
                    Some(command) => self.command(command).await?,
                    None => requesting = false,
                },
                () = frames.closed(), if !requesting => return Ok(()),
                room = frames.reserve(), if !self.unread.is_empty() => match room {
                    Ok(room) => if let Some(frame) = self.unread.pop_front() {
                        room.send(frame);
                    },
                    Err(_) => self.unread.clear(),
                },
                received = self.read(), if reading => match received? {
                    Some(Received::Answer(waiter, answer)) => drop(waiter.send(answer)),
                    Some(Received::Frame(frame)) if !frames.is_closed() => {
                        self.unread.push_back(frame);
                    }
                    _ => {}
                },
                _ = keepalive.tick(), if reading => {
                    let ping = self.exchange.ping()?;
                    self.write(ping).await?;
                }
            }
        }
    }

    /// An error is the connection's; one of the command alone goes back to
    /// its sender.
    async fn command(&mut self, command: Command) -> Result<()> {
        let (message, written) = match command {
            Command::Request(op, answer, written) => (self.exchange.request(op, answer), written),
            Command::Blob(chunk, written) => (crate::wire::blob(chunk), written),
            Command::Unanswered => return Err(unanswered()),
        };
        let _ = written.send(match message {
            Ok(message) => {
                self.write(message).await?;
                Ok(())
            }
            Err(error) => Err(error),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use plakd_wire_types::views::transcript::{Lane, RowKey, TranscriptRow};
    use plakd_wire_types::wire::NodeAddress;
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::*;
    use crate::View;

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

        async fn detached(&mut self, attachment: u64) {
            self.send(json!({"frame":"detached","attachment":attachment}))
                .await;
        }
    }

    async fn connect() -> (Connection, Peer) {
        let (near, far) = tokio::io::duplex(1 << 16);
        let host = Host::new(
            "test".into(),
            serde_json::from_value(json!({"url":"http://127.0.0.1:1"})).unwrap(),
        )
        .unwrap();
        let mut peer = Peer(WebSocketStream::from_raw_socket(far, Role::Server, None).await);
        let near: Stream = Box::new(near);
        let near = WebSocketStream::from_raw_socket(near, Role::Client, None).await;
        let open = Connection::over(near, &host, "me");
        let welcome = async {
            assert_eq!(peer.read().await.unwrap()["frame"], "hello");
            peer.send(
                json!({"frame":"welcome","proto":14,"binary_id":"host","extension":null,
                "host_generation":1,"state_key":"k","caps":[]}),
            )
            .await;
        };
        let (connection, ()) = tokio::join!(open, welcome);
        (connection.unwrap(), peer)
    }

    fn attachment(frame: &HostFrame) -> u64 {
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
        };
        let cut = row.clone();
        let read = tokio::spawn(async move {
            let whole = requests.whole(4, &cut).await.unwrap();
            // A row held whole is not read.
            assert_eq!(requests.whole(4, &whole).await.unwrap(), whole);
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
    async fn an_unanswered_request_ends_the_connection() {
        let (connection, mut peer) = connect().await;
        let (requests, mut events) = connection.split();
        let host = async {
            // Pings are answered; the request is not.
            while let Some(request) = peer.read().await {
                if request["op"]["op"] == "ping" {
                    peer.answer(&request, json!({"answer":"pong"})).await;
                }
            }
        };
        let request = requests.call(wire::Op::SessionOptions { workspace: None });
        let ended = async { tokio::join!(request, events.next(), host) };
        let ended = tokio::time::timeout(2 * REQUEST_WAIT, ended).await;
        let (answer, ended, ()) = ended.expect("both halves end");
        for error in [answer.unwrap_err(), ended.unwrap_err()] {
            assert!(matches!(error, Error::Closed(why) if why.contains("timed out")));
        }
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
                assert_eq!(attachment(&connection.next().await.unwrap()), expected);
            }
            tokio::time::sleep(PING_INTERVAL).await;
        };
        tokio::join!(host, reader);
        assert!(!connection.events.frames.is_closed());
    }

    /// A frame of attachment 1's transcript: one row at `anchor`.
    fn page(mut frame: Value, anchor: u64, text: &str, older: Option<&str>) -> Value {
        let rows = json!({"attachment":1,"part":0,"last":true,"has_older":older.is_some(),
            "older_rows":u64::from(older.is_some()),"older_bytes":0,"older_cursor":older,
            "items":[{"key":{"anchor":anchor,"lane":"runtime","ordinal":0},
                "row":{"kind":"assistant","text":text}}]});
        let rows = rows.as_object().unwrap().clone();
        frame.as_object_mut().unwrap().extend(rows);
        frame
    }

    fn snapshot(anchor: u64, text: &str, older: Option<&str>) -> Value {
        let revision = json!({"host_generation":1,"revision":1,"token":"k"});
        let frame = json!({"frame":"snapshot","scope":"root","revision":revision,"live_rows":[]});
        page(frame, anchor, text, older)
    }

    fn event(seq: u64, kind: &str, body: &Value) -> Value {
        json!({"frame":"event","attachment":1,"seq":seq,"class":"state","blobs":[],
            "observation":{"kind":kind,"body":body}})
    }

    async fn attach(connection: &mut Connection, peer: &mut Peer, first: Value) -> View {
        let node = NodeAddress {
            tree_id: "t".into(),
            agent_id: "t".into(),
        };
        let host = async {
            let attach = peer.read().await.unwrap();
            let mode = json!({"mode":"first_page"});
            peer.answer(
                &attach,
                json!({"answer":"attached","attachment":1,"transcript":mode}),
            )
            .await;
            peer.send(first).await;
            peer.send(event(1, "set_busy", &json!(true))).await;
        };
        let (view, ()) = tokio::join!(connection.attach(&node), host);
        view.unwrap()
    }

    fn texts(view: &View) -> Vec<&str> {
        view.rows().filter_map(|row| row.row.text()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_page_a_call_gave_up_on_serves_the_next_call() {
        let (mut connection, mut peer) = connect().await;
        let first = snapshot(5, "five", Some("before 5"));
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
            let frame = json!({"frame":"history_page","id":request["id"]});
            peer.send(page(frame, 4, "four", Some("before 4"))).await;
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
        let first = snapshot(1, "ab", None);
        let mut view = attach(&mut connection, &mut peer, first).await;
        let delta = |seq: u64, offset: u64| {
            let row = json!({"anchor":1,"lane":"runtime","ordinal":0});
            event(
                seq,
                "transcript_stream",
                &json!({"row":row,"offset":offset,"end":offset + 1,"text":"x"}),
            )
        };
        let host = async {
            // Two deltas past a gap ask once, and once it is answered the
            // next gap may ask again.
            for deltas in [vec![delta(3, 5), delta(4, 6)], vec![delta(5, 9)]] {
                for delta in deltas {
                    peer.send(delta).await;
                }
                let resync = peer.read().await.unwrap();
                assert_eq!(resync["op"]["intent"]["kind"], "resync_transcript");
                let accepted = json!({"answer":"accepted","duplicate":false});
                peer.answer(&resync, accepted).await;
                peer.send(snapshot(1, "abcdefg", None)).await;
            }
            peer.send(event(6, "set_busy", &json!(false))).await;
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
}
