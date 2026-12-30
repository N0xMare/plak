//! A turn cut short by a runner that restarts under its command: nobody can
//! tell what the command did, so the turn ends as one that needs a recovery.

use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::notice_remedy::NoticeRemedy;

use super::subagents::session;
use super::*;

pub(super) const PROMPT: &str = "cut this short";
/// Leaves a process that ends once `relief.flag` is there. The turn that its end
/// starts runs the command of [`PROMPT`].
pub(super) const WATCH: &str = "watch for relief";
pub(super) const WATCHING: &str = "Watching.";
pub(super) const NEXT: &str = "go on after the cut";
pub(super) const REPLY: &str = "Going on.";

/// The scripted reply of this scenario, if `prompt` is one of its messages or
/// starts the turn after [`WATCH`]. `users` is all the user said.
pub(super) fn script(users: &str, prompt: &str, calls: usize) -> Option<ScriptStep> {
    let watches = "for i in $(seq 1500); do [ -e relief.flag ] && break; sleep 0.02; done";
    let woken = users.contains(WATCH) && prompt.starts_with("Background processes finished");
    match (prompt, calls) {
        (WATCH, 0) => Some(ScriptStep::ToolCall {
            text: None,
            name: "bash".to_owned(),
            args: json!({ "command": watches, "timeout": 0 }),
        }),
        (WATCH, _) => Some(ScriptStep::Text(WATCHING.to_owned())),
        (_, 0) if woken || prompt == PROMPT => Some(ScriptStep::ToolCall {
            text: None,
            name: "bash".to_owned(),
            args: json!({ "command":
                "echo >> ran; for i in $(seq 1500); do [ -e go ] && break; sleep 0.02; done" }),
        }),
        (NEXT, _) => Some(ScriptStep::Text(REPLY.to_owned())),
        _ => None,
    }
}

/// What a turn cut short shows of the model. Some of these turns still tell it
/// of the lost command. They end without its reply, whose text stays for the
/// reader.
fn unfinished(stack: &E2eStack) -> Option<String> {
    let asked = stack.gateway.state.accounts.requests().len();
    (asked > 1).then(|| format!("echo {PROMPT}"))
}

/// How often the command started.
pub(super) fn ran(stack: &E2eStack) -> usize {
    fs::read_to_string(stack.workspace.join("ran")).map_or(0, |ran| ran.lines().count())
}

/// Restarts the runner once the scenario's command runs for the `nth` time.
pub(super) async fn cut_short(stack: &mut E2eStack, nth: usize) {
    wait_until(Duration::from_secs(20), "the command", || ran(stack) == nth).await;
    stack.runner.as_mut().unwrap().restart().await;
}

/// What a client that just opened the session is shown: how many notices offer
/// a recovery, and the last reply.
async fn shown(stack: &E2eStack, node: &wire::NodeAddress) -> (usize, Option<String>) {
    let mut conn = Connection::open(&stack.client_host, "recovery-reader")
        .await
        .unwrap();
    let view = conn.attach(node).await.unwrap();
    let (mut offers, mut reply) = (0, None);
    for row in view.rows() {
        match &row.row {
            TranscriptRow::Notice(notice) => {
                offers += usize::from(notice.remedy == Some(NoticeRemedy::RecoverSession {}));
            }
            TranscriptRow::Assistant { text } => reply = Some(text.clone()),
            _ => {}
        }
    }
    (offers, reply)
}

/// Whether the session list says that the only session needs a recovery.
pub(super) async fn needs_recovery(conn: &mut Connection) -> bool {
    let sessions = conn.sessions(false).await.unwrap();
    assert_eq!(sessions.len(), 1);
    let needed =
        |reason: &AttentionReason| matches!(reason, AttentionReason::RecoveryRequired { .. });
    sessions[0].attention.iter().any(needed)
}

/// Sends `text` and answers how its turn ended.
async fn turn(
    conn: &mut Connection,
    view: &mut plak_client::session::View,
    text: &str,
) -> TurnPhase {
    let sent = conn
        .submit(view, Mode::Prompt, text.to_owned(), Vec::new())
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(40);
    let finished = conn
        .wait(
            view,
            Some((sent, Until::Ended)),
            Some(deadline),
            &mut |_| {},
        )
        .await
        .unwrap();
    match finished.outcome {
        Outcome::Ended { phase, .. } => phase,
        other => panic!("{text}: {other:?}"),
    }
}

/// A turn that ends in doubt says so and the next message runs. Its command
/// never runs again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_turn_cut_short_by_its_runner_says_so_and_the_next_message_runs() {
    let mut stack = E2eStack::start().await;
    let mut conn = Connection::open(&stack.client_host, "recovery")
        .await
        .unwrap();
    let node = session(&stack, &mut conn).await;
    let mut view = conn.attach(&node).await.unwrap();
    let (phase, ()) = tokio::join!(turn(&mut conn, &mut view, PROMPT), cut_short(&mut stack, 1));
    assert_eq!(phase, TurnPhase::RecoveryRequired);
    assert_eq!(shown(&stack, &node).await, (1, unfinished(&stack)));
    assert!(needs_recovery(&mut conn).await);

    assert_eq!(turn(&mut conn, &mut view, NEXT).await, TurnPhase::Completed);
    let after = shown(&stack, &node).await;
    assert_eq!(after, (1, Some(REPLY.to_owned())));
    assert!(!needs_recovery(&mut conn).await);
    assert_eq!(ran(&stack), 1);
    stack.shutdown().await;
}

/// A recovery closes the turn at once, without a message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_recovery_closes_a_turn_cut_short_by_its_runner() {
    let mut stack = E2eStack::start().await;
    let mut conn = Connection::open(&stack.client_host, "recovery")
        .await
        .unwrap();
    let node = session(&stack, &mut conn).await;
    let mut view = conn.attach(&node).await.unwrap();
    // Nobody waits for this turn: the next wait must not take it for its own.
    conn.submit(&mut view, Mode::Prompt, PROMPT.to_owned(), Vec::new())
        .await
        .unwrap();
    cut_short(&mut stack, 1).await;
    let deadline = Instant::now() + Duration::from_secs(20);
    while !needs_recovery(&mut conn).await {
        assert!(Instant::now() < deadline, "the turn did not end");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    conn.control(&view, SessionIntent::Recover).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while needs_recovery(&mut conn).await {
        assert!(Instant::now() < deadline, "the recovery changed nothing");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(shown(&stack, &node).await, (1, unfinished(&stack)));
    assert_eq!(turn(&mut conn, &mut view, NEXT).await, TurnPhase::Completed);
    let after = shown(&stack, &node).await;
    assert_eq!(after, (1, Some(REPLY.to_owned())));
    assert_eq!(ran(&stack), 1);
    stack.shutdown().await;
}
