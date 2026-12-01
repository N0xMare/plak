//! Internal projection refusals stay typed until the one bounded reread.

use std::sync::{Arc, Mutex, PoisonError};

use plakous::sessions::feed::FeedTerminalOrigin;

use crate::hosted::agent_tree::{TopologyError, TreeFeed, TreeProjection, TreeProjectorError};
use crate::hosted::agent_tree_protocol::TopologyErrorCode;
use crate::hosted::agent_tree_tools::TreeDriver;
use crate::hosted::topology_runtime::ProductTopologyRuntime;

/// Applies `feed`, and once more from the session's first retained record
/// when the tree needs a refold or the feed has a gap. The feed is shared
/// with the tree writer that applies it.
pub(crate) async fn retry_tree_feed<R, A, F>(
    sessions: &plakous::sessions::AgentSessions,
    feed: TreeFeed,
    apply: A,
) -> Result<(R, TreeFeed), TopologyError>
where
    A: FnMut(Arc<TreeFeed>) -> F,
    F: Future<Output = Result<R, TreeProjectorError>>,
{
    retry_tree_feed_from(sessions, feed, FeedTerminalOrigin::TreeProjection, apply).await
}

pub(crate) async fn retry_tree_feed_from<R, A, F>(
    sessions: &plakous::sessions::AgentSessions,
    feed: TreeFeed,
    origin: FeedTerminalOrigin,
    mut apply: A,
) -> Result<(R, TreeFeed), TopologyError>
where
    A: FnMut(Arc<TreeFeed>) -> F,
    F: Future<Output = Result<R, TreeProjectorError>>,
{
    let feed = Arc::new(feed);
    match apply(Arc::clone(&feed)).await {
        Ok(result) => return Ok((result, Arc::unwrap_or_clone(feed))),
        Err(TreeProjectorError::RefoldRequired | TreeProjectorError::Gap { .. }) => {}
        Err(error) => return Err(error.into()),
    }
    let session = feed.session_id.parse().map_err(|_| {
        TopologyError::new(
            TopologyErrorCode::OperationRecoveryRequired,
            "feed session id is invalid",
        )
    })?;
    let mut reread = super::read_tree_feed_from(sessions, session, 0, origin)
        .await
        .map_err(|failure| {
            TopologyError::new(TopologyErrorCode::OperationRecoveryRequired, failure)
        })?;
    reread.reads.extend_waits_from(&feed.reads);
    let feed = Arc::new(reread);
    apply(Arc::clone(&feed))
        .await
        .map(|result| (result, Arc::unwrap_or_clone(feed)))
        .map_err(TopologyError::from)
}

/// `feed` without the records after the first one that accepted a command
/// bound to `turn_id`; all of it when none did. A turn's start folds its
/// child's feed only this far: the turn runs on while the fold reads, so a
/// fold to the tail would reach as far as the turn happened to get (spec
/// 03, child commands).
pub(crate) fn through_acceptance(
    feed: Arc<TreeFeed>,
    turn_id: plakous::model::TurnId,
) -> Arc<TreeFeed> {
    through_first(feed, |fact| {
        matches!(
            fact,
            plakous::sessions::feed::FeedFact::CommandAccepted {
                turn_id: Some(accepted),
                ..
            } if *accepted == turn_id
        )
    })
}

/// `feed` without the records after the first one that ended `turn_id`;
/// all of it when none did. A turn's end folds its child's feed only this
/// far: what the child commits after its turn ended (a parked job's
/// records, its next turn) keeps coming while the fold reads (spec 03,
/// child commands).
pub(crate) fn through_terminal(
    feed: Arc<TreeFeed>,
    turn_id: plakous::model::TurnId,
) -> Arc<TreeFeed> {
    through_first(feed, |fact| {
        matches!(
            fact,
            plakous::sessions::feed::FeedFact::TurnTerminal { turn_id: ended, .. }
                if *ended == turn_id
        )
    })
}

/// `feed` through the first record with a fact `bound` names, or all of it.
fn through_first(
    feed: Arc<TreeFeed>,
    bound: impl Fn(&plakous::sessions::feed::FeedFact) -> bool,
) -> Arc<TreeFeed> {
    let at = feed
        .records
        .iter()
        .position(|record| record.facts().iter().any(&bound));
    match at {
        Some(at) if at + 1 < feed.records.len() => {
            let mut bounded = (*feed).clone();
            bounded.records.truncate(at + 1);
            Arc::new(bounded)
        }
        _ => feed,
    }
}

/// Where a tree writer leaves the typed projector refusal its closure saw.
#[derive(Clone, Default)]
pub(crate) struct RefusalSlot(Arc<Mutex<Option<TreeProjectorError>>>);

impl RefusalSlot {
    pub(crate) fn record(&self, error: &TreeProjectorError) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.clone());
    }

    pub(crate) fn take(&self) -> Option<TreeProjectorError> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

pub(crate) async fn apply_on_driver(
    driver: &TreeDriver,
    feed: Arc<TreeFeed>,
    agent: &str,
) -> Result<TreeProjection, TreeProjectorError> {
    let driver = &driver.for_agent(agent);
    let writer = driver.clone();
    let agent_id = agent.to_owned();
    let refusal = RefusalSlot::default();
    let seen = refusal.clone();
    let (result, effects) = driver
        .mutate(move |tree| {
            if tree.revision != tree.stored_revision {
                writer.save(tree)?;
            }
            writer.fold_and_commit(tree, |tree| {
                feed.apply_checked(tree, &agent_id)
                    .inspect_err(|error| seen.record(error))
                    .map_err(TopologyError::from)
            })
        })
        .await?;
    let result = result.map_err(|error| refusal.take().unwrap_or(TreeProjectorError::Tree(error)));
    driver.settle(effects).await?;
    result
}

pub(crate) async fn apply_on_runtime(
    runtime: &ProductTopologyRuntime,
    feed: Arc<TreeFeed>,
    agent: &str,
) -> Result<TreeProjection, TreeProjectorError> {
    let agent_id = agent.to_owned();
    let refusal = RefusalSlot::default();
    let seen = refusal.clone();
    runtime
        .mutate_then_emit(false, move |tree| {
            feed.apply_checked(tree, &agent_id)
                .inspect_err(|error| seen.record(error))
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|message| {
            refusal.take().unwrap_or_else(|| {
                TreeProjectorError::Tree(TopologyError::new(
                    TopologyErrorCode::OperationRecoveryRequired,
                    message,
                ))
            })
        })
}
