//! What a turn had said of the reply it ended without, for the user alone.

use plakous::model::AttemptId;
use plakous::sessions::feed::{FeedCancelCause, FeedOperationKind, FeedOperationState};

use super::*;
use crate::hosted::cloud::tree::UnfinishedReply;
use crate::hosted::sessions::TranscriptRow;

const HALF: &str = "Half a reply";

/// `node`'s record `seq`, in which `turn` asks for a reply and ends in the
/// middle of it.
pub(super) fn breaks_off(
    node: &str,
    seq: u64,
    command: &str,
    turn: TurnId,
    outcome: FeedTurnOutcome,
) -> TreeRequest {
    let reply: AttemptId = "00000000-0000-4000-8000-000000000390".parse().unwrap();
    let asked = FeedFact::OperationAdvanced {
        operation_id: 1,
        turn_id: Some(turn),
        kind: FeedOperationKind::ProviderAttempt { attempt_id: reply },
        state: FeedOperationState::Dispatched,
    };
    let TreeRequest::Facts(mut page) = facts(node, seq, vec![asked, ended(command, turn, outcome)])
    else {
        unreachable!()
    };
    page.unfinished = Some(UnfinishedReply {
        turn: turn.to_string(),
        reply: reply.to_string(),
        text: HALF.to_owned(),
    });
    TreeRequest::Facts(page)
}

pub(super) fn transcript(tree: &TreeCoordinator<NativeDatabase>, node: &str) -> Vec<TranscriptRow> {
    tree.attach(node, None).unwrap().unwrap().transcript
}

/// The user reads in a stopped sub-agent's transcript what it was saying, also
/// after a restart and when the page comes again. Neither its parent nor its
/// own next turn is told: it is no result, and the session has no such reply.
#[test]
fn a_stopped_sub_agents_unfinished_reply_reaches_no_model() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let freeform =
        SpawnAgentRequest::test_named("review", Tier::ReadOnly, "read", "read it").freeform();
    let (child, start) = running(&tree, dir, 110, TopologyTool::SpawnAgent(freeform));
    let stopped = FeedTurnOutcome::Cancelled {
        cause: FeedCancelCause::Requested,
    };
    let page = || breaks_off("c1", 2, &start.command.command_id, turn(1), stopped);
    send(&tree, &child, 2, page(), 121);
    let shown = [TranscriptRow::assistant(HALF), TranscriptRow::Interrupted];
    assert_eq!(transcript(&tree, "c1"), shown);

    drop(tree);
    let tree = reopen(dir, 122);
    send(&tree, &child, 3, page(), 123);
    assert_eq!(transcript(&tree, "c1"), shown);

    let waited = tool(
        &tree,
        2,
        "wait",
        TopologyTool::WaitAgents(WaitAgentsRequest {
            agent_ids: Some(vec!["c1".to_owned()]),
            timeout_ms: Some(1_000),
        }),
    );
    let waited = format!("{waited:?}");
    assert!(waited.contains("c1") && !waited.contains(HALF), "{waited}");
    assert_eq!(output_json(&tree, "c1"), "");
    let again = tool(
        &tree,
        3,
        "again",
        TopologyTool::MessageAgent(mail_to("c1", "go on")),
    );
    assert_eq!(refusal(&again), "", "{again:?}");
    let told: Vec<_> = tree
        .store
        .update_with(|_, rows| {
            let mail = rows.messages().values().map(|mail| mail.body.clone());
            let commands = rows.commands().values().map(|command| command.text.clone());
            Ok(mail.chain(commands).collect())
        })
        .unwrap();
    assert!(told.iter().any(|text| text.contains("go on")), "{told:?}");
    assert!(told.iter().all(|text| !text.contains(HALF)), "{told:?}");
}
