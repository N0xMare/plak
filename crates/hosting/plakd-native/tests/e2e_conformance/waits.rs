//! A device that waits for its own message while another device uses the same
//! session. Both can write the same words or send the same picture.

use plak_client::session::{Finished, Sent, View};
use plakd_wire_types::intent::{DraftImage, SessionIntent};

use super::accounts::picture;
use super::subagents::session;
use super::*;

const LIMIT: Duration = Duration::from_secs(50);

/// A device on the session.
struct Device {
    conn: Connection,
    view: View,
}

impl Device {
    async fn open(stack: &E2eStack, node: &wire::NodeAddress) -> Self {
        let mut conn = Connection::open(&stack.client_host, "device")
            .await
            .unwrap();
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
        let done = Outcome::Ended {
            phase: TurnPhase::Completed,
            model_error_kind: None,
            seen: true,
        };
        assert_eq!(ended.outcome, done);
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
        hold.release_now();
    };
    let (ended, ()) = tokio::join!(mine.ended(sent), deleted);
    assert!(matches!(ended.outcome, Outcome::Unknown(_)), "{ended:?}");
    stack.shutdown().await;
}
