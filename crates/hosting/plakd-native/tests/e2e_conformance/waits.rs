//! A device that waits for its own message while another device uses the same
//! session. Both can write the same words or send the same picture.

use plak_client::session::{Finished, Sent, View};
use plakd_wire_types::intent::{DraftImage, SessionIntent};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::accounts::picture;
use super::recovery::{PROMPT, cut_short, needs_recovery};
use super::subagents::session;
use super::*;

const LIMIT: Duration = Duration::from_secs(50);

/// A device on the session.
struct Device {
    conn: Connection,
    view: View,
}

/// A way to the host for one connection at a time, which can be closed: the
/// connection drops, and the next waits until it is open again.
struct Relay {
    host: ClientHost,
    open: watch::Sender<bool>,
}

impl Relay {
    async fn new(stack: &E2eStack) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near = listener.local_addr().unwrap().to_string();
        let mut config = stack.client_host.config.clone();
        let far = config.url.trim_start_matches("http://").to_owned();
        config.url = format!("http://{near}");
        let (open, mut opened) = watch::channel(true);
        tokio::spawn(async move {
            while opened.wait_for(|open| *open).await.is_ok() {
                let (mut client, _) = listener.accept().await.unwrap();
                let mut server = TcpStream::connect(&far).await.unwrap();
                let carry = async {
                    // The host takes only requests that name it.
                    let mut head = [0; 16 * 1024];
                    let mut len = 0;
                    while !head[..len].ends_with(b"\r\n\r\n") {
                        match client.read(&mut head[len..]).await {
                            Ok(read) if read > 0 => len += read,
                            _ => return,
                        }
                    }
                    let head = std::str::from_utf8(&head[..len]).unwrap();
                    let head = head.replace(&near, &far);
                    server.write_all(head.as_bytes()).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                };
                tokio::select! {
                    () = carry => {}
                    _ = opened.wait_for(|open| !*open) => {}
                }
            }
        });
        let host = ClientHost::new("relay".to_owned(), config).unwrap();
        Self { host, open }
    }
}

const COMPLETED: Outcome = Outcome::Ended {
    phase: TurnPhase::Completed,
    model_error_kind: None,
    seen: true,
};

impl Device {
    async fn open(stack: &E2eStack, node: &wire::NodeAddress) -> Self {
        Self::open_on(&stack.client_host, node).await
    }

    async fn open_on(host: &ClientHost, node: &wire::NodeAddress) -> Self {
        let mut conn = Connection::open(host, "device").await.unwrap();
        let view = conn.attach(node).await.unwrap();
        Self { conn, view }
    }

    async fn send(&mut self, mode: Mode, text: &str) -> Sent {
        self.send_with(mode, text, Vec::new()).await
    }

    async fn send_with(&mut self, mode: Mode, text: &str, images: Vec<DraftImage>) -> Sent {
        let sent = self
            .conn
            .submit(&mut self.view, mode, text.to_owned(), images);
        sent.await.unwrap()
    }

    async fn ended(&mut self, sent: Sent) -> Finished {
        let (sent, end) = (Some((sent, Until::Ended)), Some(Instant::now() + LIMIT));
        let mut progress = |_: &View| {};
        let ended = self.conn.wait(&mut self.view, sent, end, &mut progress);
        ended.await.unwrap()
    }

    /// Waits for `sent`, whose turn the gateway holds for now; answers its
    /// reply.
    async fn held(&mut self, hold: &GatewayHold, sent: Sent) -> Option<String> {
        let release = async {
            hold.wait_entered().await;
            // An answer that comes now is about another turn.
            tokio::time::sleep(Duration::from_millis(500)).await;
            hold.release_now();
            Instant::now()
        };
        let ended = async { (self.ended(sent).await, Instant::now()) };
        let (released, (ended, at)) = tokio::join!(release, ended);
        assert!(at > released, "it ended with another turn: {ended:?}");
        assert_eq!(ended.outcome, COMPLETED);
        self.conn.settle(&mut self.view, &ended).await.text
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_wait_ends_with_its_own_message_whatever_another_device_does() {
    let stack = E2eStack::start().await;
    let mut conn = Connection::open(&stack.client_host, "first").await.unwrap();
    let node = session(&stack, &mut conn).await;
    let hold = &stack.gateway.state.hold;
    let mut mine = Device::open(&stack, &node).await;
    let mut theirs = Device::open(&stack, &node).await;

    // The same words, or the same picture without any, from the other device
    // ran before, unread here.
    for (text, images) in [("repeat", vec![]), ("", vec![picture()])] {
        let same = theirs.send_with(Mode::Prompt, text, images.clone()).await;
        theirs.ended(same).await;
        hold.arm();
        let sent = mine.send_with(Mode::Prompt, text, images).await;
        let reply = mine.held(hold, sent).await;
        assert_eq!(reply, Some(format!("echo {text}")));
    }

    // This device's message is queued when the other's is refused.
    hold.arm();
    let first = theirs.send(Mode::Prompt, "first").await;
    hold.wait_entered().await;
    let sent = mine.send(Mode::FollowUp, "queued").await;
    let refused = theirs.send(Mode::Prompt, "refused").await;
    let refused = theirs.ended(refused).await.outcome;
    assert!(matches!(refused, Outcome::Rejected(_)), "{refused:?}");
    hold.release_now();
    theirs.ended(first).await;
    let ended = mine.ended(sent).await;
    let reply = mine.conn.settle(&mut mine.view, &ended).await.text;
    assert_eq!(reply.as_deref(), Some("echo queued"));

    // This device last saw a turn that is over; its steer joins the next one.
    hold.arm();
    let first = theirs.send(Mode::Prompt, "first").await;
    hold.wait_entered().await;
    mine.view = mine.conn.attach(&node).await.unwrap();
    hold.release_now();
    theirs.ended(first).await;
    hold.arm();
    theirs.send(Mode::Prompt, "second").await;
    hold.wait_entered().await;
    let sent = mine.send(Mode::Steer, "and this").await;
    // Its row comes with the turn's next request, which is held in turn.
    tokio::time::sleep(Duration::from_millis(500)).await;
    hold.release_now();
    hold.arm();
    mine.held(hold, sent).await;

    // The other device deletes this one's queued message.
    hold.arm();
    theirs.send(Mode::Prompt, "last").await;
    hold.wait_entered().await;
    let sent = mine.send(Mode::FollowUp, "deleted").await;
    let deleted = async {
        let mut fresh = Device::open(&stack, &node).await;
        let end = Instant::now() + LIMIT;
        let item = loop {
            let queue = fresh.view.queue.as_ref();
            if let Some(item) = queue.and_then(|(items, _)| items.first()) {
                break item.clone();
            }
            let frame = tokio::time::timeout_at(end, fresh.conn.next()).await;
            fresh.view.apply(&frame.unwrap().unwrap());
        };
        // The waiting device has seen it by now too.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (id, revision) = (item.id.clone(), item.revision);
        let delete = SessionIntent::DeleteQueued { id, revision };
        let edit = fresh.conn.edit_queue(&mut fresh.view, delete, &item.id);
        assert!(edit.await.unwrap());
        // One that looks only now never sees it queued.
        let mut late = Device::open(&stack, &node).await;
        hold.release_now();
        late.ended(sent.clone()).await
    };
    let (ended, late) = tokio::join!(mine.ended(sent.clone()), deleted);
    for ended in [ended, late] {
        assert!(matches!(ended.outcome, Outcome::Unknown(_)), "{ended:?}");
    }
    stack.shutdown().await;
}

/// What happened while a device was away is read from the rows, which hold
/// more than its own turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_wait_over_a_lost_connection_reads_the_right_turn() {
    let mut stack = E2eStack::start().await;
    let mut conn = Connection::open(&stack.client_host, "first").await.unwrap();
    let node = session(&stack, &mut conn).await;
    let relay = Relay::new(&stack).await;
    let mut mine = Device::open_on(&relay.host, &node).await;
    let mut theirs = Device::open(&stack, &node).await;

    // The other device's prompt is refused while this one's turn runs.
    stack.gateway.state.hold.arm();
    let sent = mine.send(Mode::Prompt, "hello").await;
    stack.gateway.state.hold.wait_entered().await;
    let refused = theirs.send(Mode::Prompt, "refused").await;
    let refused = theirs.ended(refused).await.outcome;
    assert!(matches!(refused, Outcome::Rejected(_)), "{refused:?}");
    relay.open.send_replace(false);
    stack.gateway.state.hold.release_now();
    wait_idle(&mut theirs).await;
    relay.open.send_replace(true);
    let ended = mine.ended(sent.clone()).await;
    let unseen = |phase| Outcome::Ended {
        phase,
        model_error_kind: None,
        seen: false,
    };
    assert!(ended.reconnected);
    assert_eq!(ended.outcome, unseen(TurnPhase::Completed));
    let mut fresh = Device::open(&stack, &node).await;
    let last = fresh.conn.last_turn(&mut fresh.view).await.unwrap();
    assert_eq!(last.outcome, unseen(TurnPhase::Completed));
    // A program that attaches again by itself waits on with what it sent.
    let ended = fresh.ended(sent).await;
    assert_eq!(ended.outcome, unseen(TurnPhase::Completed));
    assert_eq!((ended.start, ended.reconnected), (last.start, false));

    // This device waits for the session. It sees the first turn end, and is
    // away when the queued one is cut short.
    stack.gateway.state.hold.arm();
    theirs.send(Mode::Prompt, "first").await;
    stack.gateway.state.hold.wait_entered().await;
    theirs.send(Mode::FollowUp, PROMPT).await;
    drop(mine);
    let mut mine = Device::open_on(&relay.host, &node).await;
    let first = mine.view.running_turn().map(str::to_owned);
    assert!(first.is_some());
    let gateway = Arc::clone(&stack.gateway.state);
    let ends = async {
        let end = Some(Instant::now() + LIMIT);
        let mut progress = |view: &View| {
            if view.running_turn() != first.as_deref() {
                relay.open.send_replace(false);
            }
        };
        let ended = mine.conn.wait(&mut mine.view, None, end, &mut progress);
        ended.await.unwrap()
    };
    let cut = async {
        gateway.hold.release_now();
        cut_short(&mut stack, 1).await;
        let end = Instant::now() + LIMIT;
        while !needs_recovery(&mut conn).await {
            assert!(Instant::now() < end, "it never needed a recovery");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        relay.open.send_replace(true);
    };
    let (ended, ()) = tokio::join!(ends, cut);
    assert!(ended.reconnected);
    assert_eq!(ended.outcome, unseen(TurnPhase::RecoveryRequired));
    let mut fresh = Device::open(&stack, &node).await;
    let last = fresh.conn.last_turn(&mut fresh.view).await.unwrap();
    assert_eq!(last.outcome, unseen(TurnPhase::RecoveryRequired));
    stack.shutdown().await;
}

/// Waits until the session is idle.
async fn wait_idle(device: &mut Device) {
    let end = Some(Instant::now() + LIMIT);
    if !device.view.idle() {
        let mut progress = |_: &View| {};
        let idle = device.conn.wait(&mut device.view, None, end, &mut progress);
        assert_eq!(idle.await.unwrap().outcome, COMPLETED);
    }
}
