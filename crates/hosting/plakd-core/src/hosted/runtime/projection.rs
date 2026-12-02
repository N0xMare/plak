//! The host's one projector driver (spec 02 §2.6, §4.2): it applies a
//! session's feed to its tail, page by page, one product transaction per
//! page under the cursor CAS, and runs the tree projector over the same feed.
//! Open (lease-free before the runtime open and again after it) and the live
//! loop call the same entry points.

use std::sync::Arc;

use plakous::model::SessionId;
use plakous::sessions::AgentSessions;
use plakous::sessions::feed::{FeedCursor, FeedLocator, FeedPage, FeedPageRequest, FeedSeq};

use crate::hosted::error::ReadFailure;
use crate::hosted::session_store::{ProjectedSwitch, SessionRecordStore};
use crate::hosted::sessions::SessionRecord;
use crate::hosted::sessions::projector::{
    LineageStep, ProjectionCommit, ReadItem, SessionViews, ViewWrites, read_item,
    rebuild_behind_retention,
};

use super::topology_state::TopologyRows;

#[cfg(test)]
#[path = "projection/probe_tests.rs"]
pub(crate) mod probe;

/// Most pages one pass applies. A concurrent applier that keeps moving the
/// cursor costs a page each; the bound only stops a runaway loop, and the next
/// pass continues from the stored cursor.
const MAX_PASS_PAGES: usize = 4_096;

pub(in crate::hosted::runtime) async fn queue_join(
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
) -> Result<crate::hosted::sessions::QueueCommands, String> {
    blocking(store, product_id, |store, id| {
        store.load_queue_commands(id).map_err(ReadFailure::from)
    })
    .await
    .map_err(String::from)
}

/// What the after-ack pass leaves: the queue the projected views and the
/// stored intents name, and the views' root-turn count and wake permission.
pub(in crate::hosted::runtime) struct AfterAck {
    pub(in crate::hosted::runtime) commands: crate::hosted::sessions::QueueCommands,
    pub(in crate::hosted::runtime) root_turns: u64,
    pub(in crate::hosted::runtime) wake_suppressed: bool,
    checkpoint: Option<plakous::sessions::SessionLocator>,
    applied: FeedCursor,
}

impl AfterAck {
    fn from_pass(
        projected: &ProjectedViews,
        followed: plakous::sessions::SessionLocator,
    ) -> Result<Self, String> {
        let views = &projected.views;
        let intents = projected
            .tail_intents
            .as_ref()
            .ok_or_else(|| "the after-ack projector pass did not reach the feed tail".to_owned())?;
        Ok(Self {
            commands: crate::hosted::sessions::QueueCommands::from_join(intents, Some(views)),
            root_turns: views.state.counters.root_turns,
            wake_suppressed: views.wake_suppressed(intents),
            checkpoint: views.state.projected_locator(None),
            applied: FeedCursor::new(followed.session_id(), views.cursor),
        })
    }

    fn through(
        self,
        followed: plakous::sessions::SessionLocator,
        through: Option<FeedSeq>,
    ) -> Result<Self, String> {
        if self.applied.session_id() != followed.session_id()
            || self.checkpoint.is_some_and(|head| {
                head.session_id() != followed.session_id()
                    || head.branch_id() != followed.branch_id()
            })
            || through.is_some_and(|seq| self.checkpoint.is_none() || self.applied.applied() < seq)
        {
            return Err(
                "the projector has not applied the acknowledged branch and watermark".to_owned(),
            );
        }
        Ok(self)
    }
}

/// The projector pass after an acknowledged command. The session's live
/// projector serves it when there is one, so its cached views stay current
/// and nothing reloads them; otherwise a pass from the stored views.
pub(in crate::hosted::runtime) async fn queue_after_ack(
    sessions: &AgentSessions,
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
    followed: plakous::sessions::SessionLocator,
    through: Option<FeedSeq>,
    live: Option<(&mut live::LiveProjector, &live::LiveTarget)>,
) -> Result<AfterAck, String> {
    tokio::time::timeout(
        super::host_loop::FINAL_PROJECTION_BOUND,
        after_ack_pass(sessions, store, product_id, followed, live),
    )
    .await
    .unwrap_or_else(|_| Err("the after-ack projector pass exceeded its bound".to_owned()))?
    .through(followed, through)
}

/// The pass `queue_after_ack` bounds: the feed to its tail, then the queue
/// those views and the stored intents name.
async fn after_ack_pass(
    sessions: &AgentSessions,
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
    followed: plakous::sessions::SessionLocator,
    live: Option<(&mut live::LiveProjector, &live::LiveTarget)>,
) -> Result<AfterAck, String> {
    match live.filter(|(_, target)| {
        target.product_id == product_id
            && target.followed.session_id() == followed.session_id()
            && target.followed.branch_id() == followed.branch_id()
    }) {
        Some((live, target)) => live.settle_after_ack(target.clone()).await,
        None => AfterAck::from_pass(
            &project_to_tail_cached(sessions, store, product_id, followed, None).await?,
            followed,
        ),
    }
}

/// Step 0 of the reopen (spec 02 §4.2): a lease-free projector pass to the
/// feed's tail. Returns the head the views now name on the record's branch,
/// which is what the runtime opens; `None` for a session with no runtime yet
/// or no stored record.
///
/// # Errors
///
/// The pass's refusal; nothing past the last committed page is applied.
pub(crate) async fn project_before_open(
    sessions: &AgentSessions,
    store: &Arc<dyn SessionRecordStore>,
    session: &SessionRecord,
) -> Result<Option<plakous::sessions::SessionLocator>, ReadFailure> {
    let Some(recorded) = session.plakous_locator else {
        return Ok(None);
    };
    if session.store_revision == 0 {
        return Ok(None);
    }
    let pass = project_to_tail(sessions, store, &session.id, recorded);
    #[cfg(test)]
    let pass = probe::CALLER.scope(probe::Caller::Open, pass);
    let views = pass.await?;
    Ok(Some(projected_head(recorded, &views)))
}

/// A product session after a lease-free projector pass to its feed tail.
#[derive(Clone, Debug)]
pub struct ProjectedSession {
    /// The head the views name on the record's branch.
    pub head: plakous::sessions::SessionLocator,
    /// Command submissions the feed holds no fact for, by command id.
    pub pending_commands: Vec<String>,
    /// Workflow requests the feed holds no fact for, by operation id.
    pub pending_workflows: Vec<String>,
}

/// The lease-free projector pass `plakd session export` and `plakd session gc`
/// run first (spec 02 §2.5.1, §2.5.3): applies `session`'s feed to its tail
/// and names the head the views now hold and the intents no fact settled.
/// `None` for a session with no runtime yet or no stored record. Safe beside
/// a live owner: every write is a product transaction under the cursor CAS.
///
/// # Errors
///
/// The pass's refusal; nothing past the last committed page is applied.
pub async fn project_session(
    sessions: &AgentSessions,
    store: &Arc<dyn SessionRecordStore>,
    session: &SessionRecord,
) -> Result<Option<ProjectedSession>, String> {
    let Some(recorded) = session.plakous_locator else {
        return Ok(None);
    };
    if session.store_revision == 0 {
        return Ok(None);
    }
    let views = project_to_tail(sessions, store, &session.id, recorded).await?;
    let intents = blocking(store, &session.id, |store, id| {
        store.load_intents(id).map_err(ReadFailure::from)
    })
    .await?;
    let head = projected_head(recorded, &views);
    Ok(Some(ProjectedSession {
        head,
        pending_commands: crate::hosted::sessions::projector::pending_command_ids(&views, &intents),
        pending_workflows: crate::hosted::sessions::projector::pending_workflow_operation_ids(
            &views, &intents,
        ),
    }))
}

/// Selects the exact head open follows after its projector pass. Views of
/// another branch never replace the session's construction binding.
#[doc(hidden)]
#[must_use]
pub fn projected_head(
    recorded: plakous::sessions::SessionLocator,
    views: &SessionViews,
) -> plakous::sessions::SessionLocator {
    views.projected_locator(Some(recorded)).unwrap_or(recorded)
}

/// The exact-source check of a fork, rebind, switch or clear, made on views
/// projected to the feed's tail: the head they name on the record's branch
/// must be the attached head, and the record is bound to it. The live
/// record's own copy is refreshed only by a terminal publication that
/// finished inside its bound, so it can lag the attached head while idle.
/// A refusal leaves the record unchanged.
pub(super) fn bind_attached_head(
    session: &mut SessionRecord,
    views: &SessionViews,
    attached: plakous::sessions::SessionLocator,
) -> bool {
    if views.projected_locator(session.plakous_locator) != Some(attached) {
        return false;
    }
    session.plakous_locator = Some(attached);
    true
}

/// The head the views name.
pub(crate) fn head_locator(views: &SessionViews) -> Option<plakous::sessions::SessionLocator> {
    views.state.head.map(|head| {
        plakous::sessions::SessionLocator::new(head.session_id, head.branch_id, head.checkpoint_id)
    })
}

/// Applies `runtime_session`'s feed to product session `product_id`'s views
/// through the tail observed in the pass. Needs no lease: every write is a
/// product transaction under the cursor CAS, so a concurrent or late applier
/// changes nothing and both converge.
///
/// # Errors
///
/// A refused feed read, an unappliable page or a store failure; the stored
/// views and cursor stay where the last committed page left them.
pub(crate) async fn project_to_tail(
    sessions: &AgentSessions,
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
    followed: plakous::sessions::SessionLocator,
) -> Result<SessionViews, ReadFailure> {
    project_to_tail_cached(sessions, store, product_id, followed, None)
        .await
        .map(|projected| projected.views)
}

pub(super) async fn project_to_tail_interruptible(
    sessions: &AgentSessions,
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
    followed: plakous::sessions::SessionLocator,
    interrupted: impl Fn() -> bool,
    progress: impl Fn(FeedSeq, FeedSeq),
) -> Result<SessionViews, ReadFailure> {
    Box::pin(project_to_tail_controlled(
        sessions,
        store,
        product_id,
        followed,
        None,
        interrupted,
        progress,
    ))
    .await
    .map(|projected| projected.views)
}

/// Owned projector state. Same-cursor workflow joins in the store may be newer;
/// this is not a fresh snapshot of the store's joined workflow bookkeeping.
pub(super) struct ProjectedViews {
    pub(super) views: SessionViews,
    /// None after a store reload: reconcile all retained settled rows once.
    changed: Option<std::collections::BTreeSet<crate::hosted::sessions::projector::RowKey>>,
    /// Local intents read after the empty tail page, never ancestor deliveries.
    tail_intents: Option<crate::hosted::sessions::projector::ProductIntents>,
}

async fn project_to_tail_cached(
    sessions: &AgentSessions,
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
    followed: plakous::sessions::SessionLocator,
    cached: Option<SessionViews>,
) -> Result<ProjectedViews, ReadFailure> {
    Box::pin(project_to_tail_controlled(
        sessions,
        store,
        product_id,
        followed,
        cached,
        || false,
        |_, _| {},
    ))
    .await
}

async fn project_to_tail_controlled(
    sessions: &AgentSessions,
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
    followed: plakous::sessions::SessionLocator,
    cached: Option<SessionViews>,
    interrupted: impl Fn() -> bool,
    progress: impl Fn(FeedSeq, FeedSeq),
) -> Result<ProjectedViews, ReadFailure> {
    #[cfg(test)]
    let _entry = probe::enter(product_id);
    let mut changed = cached.as_ref().map(|_| std::collections::BTreeSet::new());
    let runtime_session = followed.session_id();
    let mut views = match cached {
        Some(views) => views,
        None => load_views(store, product_id).await?,
    };
    let inherited = blocking(store, product_id, |store, id| {
        store
            .load_inherited_submissions(id)
            .map_err(ReadFailure::from)
    })
    .await?;
    for _ in 0..MAX_PASS_PAGES {
        if interrupted() {
            return Err("projection interrupted between pages".to_owned().into());
        }
        // A target's atomic join can seed only a source's completion at zero.
        // Its branch lineage still comes from the source's publishing records.
        if views.state.lineage.is_empty() {
            views.state.lineage =
                seed_lineage(sessions, runtime_session, followed.branch_id()).await?;
        }
        if views
            .state
            .runtime_session_id
            .is_some_and(|followed| followed != runtime_session)
        {
            return Err("the product session's views follow another runtime session"
                .to_owned()
                .into());
        }
        let (page, mut intents) = page_with_intents(store, product_id, &inherited, async {
            sessions
                .feed_page(FeedPageRequest::after(FeedCursor::new(
                    runtime_session,
                    views.cursor,
                )))
                .await
                .map_err(|error| {
                    ReadFailure::store("the projector could not read the feed", &error)
                })
        })
        .await?;
        let tail = match &page {
            FeedPage::Records { tail, .. } | FeedPage::BehindRetention { tail, .. } => *tail,
            _ => return Err("the projector read an unknown feed page".to_owned().into()),
        };
        progress(views.cursor, tail);
        let (mut next, writes, terminal_usages, abandonments) = match page {
            FeedPage::Records {
                records,
                retained_from,
                ..
            } if records.is_empty() => {
                let previous = views.state.clone();
                views.state.observe_retained_from(retained_from.get());
                views.consume_before_retention(&intents);
                if views.state != previous {
                    let mut writes =
                        ViewWrites::between(&SessionViews::empty(), &SessionViews::empty());
                    writes.expected_cursor = views.cursor;
                    writes.cursor = views.cursor;
                    let (outcome, next) = blocking(store, product_id, move |store, id| {
                        let outcome = store.commit_projection_views(id, &writes, &views.state)?;
                        Ok((outcome, views))
                    })
                    .await?;
                    views = next;
                    if outcome == ProjectionCommit::CursorMoved {
                        changed = None;
                        views = load_views(store, product_id).await?;
                        continue;
                    }
                }
                let (outcome, next) = blocking(store, product_id, move |store, id| {
                    let outcome = rejoin_clear_source(store, id, &views)?;
                    Ok((outcome, views))
                })
                .await?;
                views = next;
                if outcome == ProjectionCommit::CursorMoved {
                    changed = None;
                    views = load_views(store, product_id).await?;
                    continue;
                }
                for request in &intents.workflow_requests {
                    if request.kind != crate::hosted::sessions::SessionWorkflowKind::New
                        || intents
                            .workflow_consumed(&request.operation_id, views.state.retained_from)
                        || views.state.workflows.contains_key(&request.operation_id)
                    {
                        continue;
                    }
                    let target_id = request.successor_product_id();
                    let target = match blocking(store, &target_id, |store, id| {
                        store.load(id).map_err(ReadFailure::from)
                    })
                    .await
                    {
                        Ok(target) => target,
                        Err(error) if error.to_string() == "session not found" => continue,
                        Err(error) => return Err(error),
                    };
                    let operation =
                        plakous::sessions::SessionOperationId::new(&target.create_operation_id)
                            .map_err(|error| error.to_string())?;
                    let locator = AgentSessions::genesis_locator_for(&operation)
                        .map_err(|error| error.to_string())?;
                    let page = match sessions
                        .feed_page(FeedPageRequest::after(FeedCursor::new(
                            locator.session_id(),
                            FeedSeq::ZERO,
                        )))
                        .await
                    {
                        Ok(page) => page,
                        Err(error)
                            if error.kind()
                                == plakous::sessions::AgentSessionsErrorKind::NotFound =>
                        {
                            continue;
                        }
                        Err(error) => return Err(error.to_string().into()),
                    };
                    // An absent genesis has no admission fact and is withdrawn
                    // by open; never retry create from an unresolved intent.
                    if matches!(page, FeedPage::Records { ref records, .. } if records.is_empty()) {
                        continue;
                    }
                    let target_views =
                        Box::pin(project_to_tail(sessions, store, &target_id, locator)).await?;
                    if let Some(completion) =
                        crate::hosted::sessions::projector::new_session_completion(
                            request,
                            &target,
                            &target_views.state,
                        )
                    {
                        views
                            .state
                            .workflows
                            .insert(request.operation_id.clone(), completion);
                    }
                }
                intents
                    .submissions
                    .truncate(intents.submissions.len() - inherited.len());
                return Ok(ProjectedViews {
                    views,
                    changed,
                    tail_intents: Some(intents),
                });
            }
            FeedPage::Records {
                records,
                retained_from,
                ..
            } => {
                let mut projection =
                    crate::hosted::sessions::projector::run(sessions, views, &intents, &records)
                        .await
                        .map_err(|error| error.to_string())?;
                if retained_from.get() > 1 {
                    projection
                        .views
                        .state
                        .observe_retained_from(retained_from.get());
                }
                (
                    projection.views,
                    projection.writes,
                    projection.terminal_usages,
                    projection.abandonments,
                )
            }
            FeedPage::BehindRetention {
                retained_from,
                tail,
                heads,
            } => {
                let rebuilt =
                    behind_retention(sessions, &views, followed, retained_from, tail, &heads)
                        .await?;
                let mut rebuilt = rebuilt;
                let session = blocking(store, product_id, |store, id| {
                    store.load(id).map_err(ReadFailure::from)
                })
                .await?;
                let operation =
                    plakous::sessions::SessionOperationId::new(&session.create_operation_id)
                        .map_err(|error| error.to_string())?;
                let genesis = AgentSessions::genesis_locator_for(&operation)
                    .map_err(|error| error.to_string())?;
                // The retained runtime session proves this keyed create committed,
                // even when its SessionCreated fact has been pruned.
                if genesis.session_id() == runtime_session {
                    rebuilt.state.created_operation_id = Some(session.create_operation_id);
                }
                let writes = full_writes(&views, &rebuilt);
                (rebuilt, writes, Vec::new(), Vec::new())
            }
            _ => return Err("the projector read an unknown feed page".to_owned().into()),
        };
        if let Some(changed) = &mut changed {
            changed.extend(writes.upserts.iter().map(|(key, _)| *key));
            changed.extend(writes.deletes.iter().copied());
        }
        next.consume_before_retention(&intents);
        let observations = terminal_usages;
        let switch = pending_switch(store, product_id, &intents, &writes).await?;
        let (outcome, next) = if let Some(switch) = switch {
            publish_switch(
                store,
                product_id,
                writes,
                next,
                switch,
                observations,
                abandonments,
            )
            .await?
        } else {
            blocking(store, product_id, move |store, id| {
                let outcome = store.commit_projection_views(id, &writes, &next.state)?;
                if outcome == ProjectionCommit::Applied {
                    store.emit_projected_turn_usages(id, &observations);
                    store.emit_projected_abandonments(&abandonments);
                }
                Ok((outcome, next))
            })
            .await?
        };
        match outcome {
            ProjectionCommit::Applied => views = next,
            ProjectionCommit::CursorMoved => {
                changed = None;
                views = load_views(store, product_id).await?;
            }
        }
        progress(views.cursor, tail);
    }
    Ok(ProjectedViews {
        views,
        changed,
        tail_intents: None,
    })
}

async fn pending_switch(
    store: &Arc<dyn SessionRecordStore>,
    id: &str,
    intents: &crate::hosted::sessions::projector::ProductIntents,
    writes: &ViewWrites,
) -> Result<Option<ProjectedSwitch>, ReadFailure> {
    let mut switch = None;
    for successor in &writes.successors {
        let Some(request) = successor
            .operation_id
            .as_deref()
            .and_then(|id| intents.workflow_request(id))
        else {
            continue;
        };
        let crate::hosted::sessions::SessionWorkflowKind::Switch(selection) = &request.kind else {
            continue;
        };
        let operation_id = request.operation_id.clone();
        let workflow = operation_id.clone();
        let Some(tree_id) = blocking(store, id, move |store, _| {
            store
                .pending_switch_tree(&workflow)
                .map_err(ReadFailure::from)
        })
        .await?
        else {
            continue;
        };
        if switch.is_some() {
            return Err("a product page would settle multiple pending tree switches".into());
        }
        switch = Some(ProjectedSwitch {
            tree_id,
            operation_id,
            successor_id: request.successor_product_id(),
            roster_digest: selection.roster_digest.clone(),
            source: request.source_locator,
            target: plakous::sessions::SessionLocator::new(
                successor.target.session_id,
                successor.target.branch_id,
                successor.target.checkpoint_id,
            ),
        });
    }
    Ok(switch)
}

enum SwitchCommitError {
    Moved,
    Refused(ReadFailure),
}

impl From<crate::orchestration::protocol::TopologyError> for SwitchCommitError {
    fn from(error: crate::orchestration::protocol::TopologyError) -> Self {
        Self::Refused(error.message.into())
    }
}

async fn publish_switch(
    store: &Arc<dyn SessionRecordStore>,
    id: &str,
    writes: ViewWrites,
    next: SessionViews,
    switch: ProjectedSwitch,
    observations: Vec<crate::hosted::sessions::projector::ProjectedTurnUsage>,
    abandonments: Vec<crate::hosted::sessions::projector::ProjectedAbandonment>,
) -> Result<(ProjectionCommit, SessionViews), ReadFailure> {
    let Some(runtime) = crate::hosted::topology_runtime::lookup(&switch.tree_id) else {
        return blocking(store, id, move |store, id| {
            let result = store.project_switch(id, &writes, &next.state, &switch, None)?;
            if result == ProjectionCommit::Applied {
                store.emit_projected_turn_usages(id, &observations);
                store.emit_projected_abandonments(&abandonments);
            }
            Ok((result, next))
        })
        .await;
    };
    let scope = id.to_owned();
    let records = store.clone();
    let change = switch.clone();
    let expected = writes.expected_cursor;
    let view_state = next.state.clone();
    let published = runtime
        .driver()
        .publish_product(
            move |tree| change.apply(tree),
            move |tree, claim| match records.project_switch(
                &scope,
                &writes,
                &view_state,
                &switch,
                Some((tree, claim)),
            ) {
                Ok(ProjectionCommit::Applied) => {
                    records.emit_projected_turn_usages(&scope, &observations);
                    records.emit_projected_abandonments(&abandonments);
                    Ok(())
                }
                Ok(ProjectionCommit::CursorMoved) => Err(SwitchCommitError::Moved),
                Err(error) => Err(SwitchCommitError::Refused(error.into())),
            },
        )
        .await;
    match published {
        Ok(()) => Ok((ProjectionCommit::Applied, next)),
        Err(SwitchCommitError::Moved) => Ok((ProjectionCommit::CursorMoved, next)),
        Err(SwitchCommitError::Refused(error)) => {
            if load_views(store, id)
                .await
                .is_ok_and(|views| views.cursor != expected)
            {
                Ok((ProjectionCommit::CursorMoved, next))
            } else {
                Err(error)
            }
        }
    }
}

async fn load_views(
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
) -> Result<SessionViews, String> {
    #[cfg(test)]
    probe::view_read(product_id);
    blocking(store, product_id, |store, id| {
        Ok(store.load_views(id)?.unwrap_or_else(SessionViews::empty))
    })
    .await
    .map_err(String::from)
}

async fn page_with_intents(
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
    inherited: &[crate::hosted::sessions::projector::Submission],
    page: impl Future<Output = Result<FeedPage, ReadFailure>>,
) -> Result<(FeedPage, crate::hosted::sessions::projector::ProductIntents), ReadFailure> {
    let page = page.await?;
    // Every intent precedes its submission, so a page read before this
    // snapshot cannot name an intent the snapshot missed.
    let empty = matches!(&page, FeedPage::Records { records, .. } if records.is_empty());
    let mut intents = blocking(store, product_id, move |store, id| {
        if empty {
            store.load_intents_without_notices(id)
        } else {
            store.load_intents(id)
        }
        .map_err(ReadFailure::from)
    })
    .await?;
    // Ancestor submissions are immutable; only our own intent snapshot must
    // follow each page read to observe concurrent submissions.
    intents.submissions.extend(inherited.iter().cloned());
    Ok((page, intents))
}

/// An idle target only writes when its creation fact repairs a missing clear
/// settlement (for example after source view deletion). Ordinary idle passes
/// and already-joined clears must not consume a product commit.
fn rejoin_clear_source(
    store: &dyn SessionRecordStore,
    product_id: &str,
    views: &SessionViews,
) -> Result<ProjectionCommit, ReadFailure> {
    if views
        .state
        .created_operation_id
        .as_deref()
        .is_none_or(|operation| !operation.ends_with(":create"))
    {
        return Ok(ProjectionCommit::Applied);
    }
    let target = store.load(product_id)?;
    let (Some(source_id), Some(operation)) = (
        target.source_product_session_id.as_deref(),
        target.source_workflow_operation_id.as_deref(),
    ) else {
        return Ok(ProjectionCommit::Applied);
    };
    let intents = store.load_intents(source_id)?;
    let Some(completion) = intents.workflow_request(operation).and_then(|request| {
        crate::hosted::sessions::projector::new_session_completion(request, &target, &views.state)
    }) else {
        return Ok(ProjectionCommit::Applied);
    };
    let source_views = store
        .load_views(source_id)?
        .unwrap_or_else(SessionViews::empty);
    if !intents.workflow_consumed(operation, source_views.state.retained_from)
        && source_views.state.workflows.get(operation) != Some(&completion)
    {
        return store
            .commit_projection_views(product_id, &ViewWrites::between(views, views), &views.state)
            .map_err(ReadFailure::from);
    }
    Ok(ProjectionCommit::Applied)
}

/// Runs one store call on the blocking pool: a slow SQLite commit never holds
/// a runtime worker, so the background task cannot stall the host's executor.
async fn blocking<T: Send + 'static>(
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
    call: impl FnOnce(&dyn SessionRecordStore, &str) -> Result<T, ReadFailure> + Send + 'static,
) -> Result<T, ReadFailure> {
    let store = Arc::clone(store);
    let product_id = product_id.to_owned();
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        return probe::store_call(&product_id, || call(&*store, &product_id));
        #[cfg(not(test))]
        call(&*store, &product_id)
    })
    .await
    .map_err(|_| ReadFailure::from("the projector's store call did not complete"))?
}

/// The branch lineage a product session's views start from when it has none
/// stored: empty for the session's first branch (its `Created` record seeds
/// it), else the chain of `Branched` records that published `branch`, so a
/// successor rebuilds from its source's records below each of them.
async fn seed_lineage(
    sessions: &AgentSessions,
    runtime_session: SessionId,
    branch: plakous::model::BranchId,
) -> Result<Vec<LineageStep>, ReadFailure> {
    let mut created = None;
    let mut published = std::collections::BTreeMap::new();
    let mut behind = false;
    let mut cursor = FeedCursor::start(runtime_session);
    loop {
        let page = sessions
            .feed_page(FeedPageRequest::after(cursor))
            .await
            .map_err(|error| ReadFailure::store("the projector could not read the feed", &error))?;
        let records = match page {
            FeedPage::Records { records, .. } => records,
            FeedPage::BehindRetention { retained_from, .. } => {
                behind = true;
                cursor = FeedCursor::new(
                    runtime_session,
                    FeedSeq::new(retained_from.get().saturating_sub(1)),
                );
                continue;
            }
            _ => return Err("the projector read an unknown feed page".to_owned().into()),
        };
        let Some(last) = records.last() else {
            break;
        };
        cursor = cursor.advanced_past(last);
        for record in &records {
            let header = record.header();
            match header.change {
                plakous::sessions::feed::FeedChange::Created { .. } => {
                    created.get_or_insert(header.branch_id);
                }
                plakous::sessions::feed::FeedChange::Branched { source, .. } => {
                    published.insert(header.branch_id, (source.branch_id, header.seq.get()));
                }
                _ => {}
            }
        }
    }
    let mut lineage = Vec::new();
    let mut current = branch;
    while Some(current) != created {
        let Some((source, seq)) = published.get(&current).copied() else {
            if behind {
                break;
            }
            return Err("the product session's branch has no publishing record"
                .to_owned()
                .into());
        };
        lineage.push(LineageStep {
            branch_id: current,
            from_seq: seq,
        });
        if lineage.len() > published.len() {
            return Err("the feed's branch lineage is cyclic".to_owned().into());
        }
        current = source;
    }
    if lineage.is_empty() && !behind {
        return Ok(lineage);
    }
    lineage.push(LineageStep {
        branch_id: current,
        from_seq: 0,
    });
    lineage.reverse();
    Ok(lineage)
}

/// The views of a session whose cursor fell behind the feed's retention,
/// seeded from its branch's current head (spec 02 §2.6).
async fn behind_retention(
    sessions: &AgentSessions,
    views: &SessionViews,
    followed: plakous::sessions::SessionLocator,
    retained_from: FeedSeq,
    tail: FeedSeq,
    heads: &[plakous::sessions::SessionLocator],
) -> Result<SessionViews, String> {
    let head = heads
        .iter()
        .find(|head| head.branch_id() == followed.branch_id())
        .copied()
        .ok_or_else(|| {
            "the feed is behind retention and names no followed branch head".to_owned()
        })?;
    let source = sessions
        .transcript_source(head)
        .await
        .map_err(|error| format!("the projector could not read the head's history: {error}"))?;
    let history: Vec<ReadItem> = source
        .tail(
            crate::hosted::sessions::MAX_TRANSCRIPT_LINES,
            crate::hosted::sessions::MAX_TRANSCRIPT_BYTES,
        )
        .items()
        .iter()
        .map(read_item)
        .collect();
    let lineage = if views.state.lineage.is_empty() {
        vec![LineageStep {
            branch_id: head.branch_id(),
            from_seq: 0,
        }]
    } else {
        views.state.lineage.clone()
    };
    Ok(rebuild_behind_retention(
        lineage,
        followed.session_id(),
        retained_from,
        tail,
        FeedLocator {
            session_id: head.session_id(),
            branch_id: head.branch_id(),
            checkpoint_id: head.checkpoint_id(),
        },
        &history,
    ))
}

/// The writes that replace `from`'s rows with `to`'s.
fn full_writes(from: &SessionViews, to: &SessionViews) -> ViewWrites {
    ViewWrites::between(from, to)
}

/// The four points at which the root's tree projector runs (spec 03 §4.4).
/// Nothing else runs it: a notification, an intent or an idle tick alone
/// never does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RootTreePass {
    /// A model round started: through the committed prefix its
    /// `ModelStarted` captured.
    Round { through: u64 },
    /// The command acknowledgement: through its publication sequence.
    Acknowledged { through: u64 },
    /// Before a root prompt is admitted: to the feed's tail.
    Admission,
    /// The admission pass for an automatic wake has its own diagnostic origin.
    WakeAdmission,
    /// A settled turn, or idle entry (open, recovery, a workflow, release):
    /// to the feed's tail.
    Settled,
}

/// Runs the tree projector over the root session's feed past the tree's
/// cursor for it (spec 03 §14.3) at one of the four mandated points, and
/// saves the tree. A session without a tree has nothing to apply.
///
/// # Errors
///
/// A refused feed read, a refused page or a refused tree save; the tree's
/// cursor stays where it was and the next pass applies the same records.
pub(crate) async fn root_tree_pass(
    sessions: &AgentSessions,
    rows: &(dyn TopologyRows + Sync),
    tree_id: &str,
    runtime_session: SessionId,
    point: RootTreePass,
) -> Result<TreePassOutcome, ReadFailure> {
    use plakous::sessions::feed::FeedTerminalOrigin;

    #[cfg(test)]
    if probe::root_tree_pass(tree_id, point) {
        return Err("the root tree pass was refused".to_owned().into());
    }
    let pass = match point {
        RootTreePass::Round { through } | RootTreePass::Acknowledged { through } => {
            TreePass::RunningTurn { through }
        }
        RootTreePass::Admission | RootTreePass::WakeAdmission | RootTreePass::Settled => {
            TreePass::BetweenTurns
        }
    };
    let origin = match point {
        RootTreePass::WakeAdmission => FeedTerminalOrigin::WakeAdmission,
        _ => FeedTerminalOrigin::TreeProjection,
    };
    project_tree_as(sessions, rows, tree_id, runtime_session, pass, origin).await
}

/// When a tree pass runs, which decides how much work it may do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TreePass {
    /// Between root turns (admission and settled-turn or idle-entry passes):
    /// a page that needs a refold rereads the feed from its start.
    BetweenTurns,
    /// After command acknowledgement and once per model round: only the
    /// in-process tree and records past its cursor through the captured
    /// committed prefix, and never a refold.
    RunningTurn { through: u64 },
}

/// What one tree pass did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TreePassOutcome {
    /// Nothing to apply: no tree, or (running turn) no record past the cursor.
    /// Nothing was published.
    Idle,
    /// The records past the cursor were applied and the tree published.
    Applied,
    /// The page needs a refold or has a gap. A running turn leaves it, cursor
    /// and receipts untouched, for the end-of-turn or pre-submission pass.
    Deferred(String),
}

/// [`project_tree`], told whether a root turn is running.
///
/// While the root's turn runs ([`TreePass::RunningTurn`]) settlement is still
/// a projection of the caller's feed (spec 03 §4.4): a wait whose call the
/// root's history committed retires its receipt within that round instead
/// of at the turn's terminal. The pass is bounded by the records the root
/// committed since the previous pass. It costs one feed read past the cursor
/// per round and one tree save per round that committed anything, inline in
/// the turn's drive loop while the model streams, under the runtime's mutex,
/// which orders it with the turn's own tree writes. A page that would need a
/// refold (a reread from the feed's start and two tree clones) is deferred
/// instead, so the drive loop never waits on one.
///
/// # Errors
///
/// A refused feed read, a refused page (between turns) or a refused tree
/// save; the tree's cursor stays and a later pass applies the same records.
pub(crate) async fn project_tree_as(
    sessions: &AgentSessions,
    rows: &(dyn TopologyRows + Sync),
    tree_id: &str,
    runtime_session: SessionId,
    pass: TreePass,
    origin: plakous::sessions::feed::FeedTerminalOrigin,
) -> Result<TreePassOutcome, ReadFailure> {
    let session_key = runtime_session.to_string();
    let runtime = crate::hosted::topology_runtime::lookup(tree_id);
    let read = |tree: &crate::hosted::agent_tree::ProductAgentTree| {
        (tree.root_agent_id.clone(), tree.feed_cursor(&session_key))
    };
    let (root, cursor) = match (&runtime, pass) {
        (Some(runtime), _) => runtime.read(read).map_err(|error| error.message)?,
        (None, TreePass::RunningTurn { .. }) => return Ok(TreePassOutcome::Idle),
        (None, TreePass::BetweenTurns) => match rows.tree(tree_id)? {
            Some(tree) => read(&tree),
            None => return Ok(TreePassOutcome::Idle),
        },
    };
    let feed = crate::hosted::agent::read_tree_feed_from(sessions, runtime_session, cursor, origin)
        .await?;
    if let Some(runtime) = runtime {
        if let TreePass::RunningTurn { through } = pass {
            return Ok(apply_running_root_feed(&runtime, &feed, &root, through).await?);
        }
        crate::hosted::agent::feed_projection::retry_tree_feed_from(
            sessions,
            feed,
            origin,
            |feed| crate::hosted::agent::feed_projection::apply_on_runtime(&runtime, feed, &root),
        )
        .await
        .map_err(|error| error.message)?;
        return Ok(TreePassOutcome::Applied);
    }
    let Some(mut tree) = rows.tree(tree_id)? else {
        return Ok(TreePassOutcome::Idle);
    };
    let before = tree.feed_cursor(&session_key);
    crate::hosted::agent::feed_projection::retry_tree_feed_from(sessions, feed, origin, |feed| {
        std::future::ready(feed.apply_checked(&mut tree, &root))
    })
    .await
    .map_err(|error| error.message)?;
    if tree.feed_cursor(&session_key) == before {
        return Ok(TreePassOutcome::Applied);
    }
    rows.save_tree(&mut tree)?;
    Ok(TreePassOutcome::Applied)
}

/// The running-turn half of [`project_tree_as`] over a page already read:
/// no record past the cursor publishes nothing, and a page that needs a
/// refold or has a gap is deferred rather than reread.
///
/// # Errors
///
/// Any other projector refusal or a refused tree save, with nothing applied.
pub(crate) async fn apply_running_root_feed(
    runtime: &crate::hosted::topology_runtime::ProductTopologyRuntime,
    feed: &crate::hosted::agent_tree::TreeFeed,
    root: &str,
    through: u64,
) -> Result<TreePassOutcome, String> {
    if feed.below_retained.is_some() {
        return Ok(TreePassOutcome::Deferred(
            "running tree prefix is behind feed retention".to_owned(),
        ));
    }
    let mut feed = feed.clone();
    feed.records
        .retain(|record| record.header().seq.get() <= through);
    if feed.records.is_empty() {
        return Ok(TreePassOutcome::Idle);
    }
    running_pass_outcome(
        crate::hosted::agent::feed_projection::apply_on_runtime(runtime, Arc::new(feed), root)
            .await,
    )
}

pub(in crate::hosted::runtime) fn running_pass_outcome(
    applied: Result<
        crate::hosted::agent_tree::TreeProjection,
        crate::hosted::agent_tree::TreeProjectorError,
    >,
) -> Result<TreePassOutcome, String> {
    use crate::hosted::agent_tree::TreeProjectorError;
    match applied {
        Ok(_) => Ok(TreePassOutcome::Applied),
        Err(error @ (TreeProjectorError::RefoldRequired | TreeProjectorError::Gap { .. })) => {
            Ok(TreePassOutcome::Deferred(error.to_string()))
        }
        Err(error) => Err(error.to_string()),
    }
}

pub(super) mod child;
pub(super) mod live;
pub(super) mod presentation;
pub(super) mod transcript;

#[cfg(test)]
mod tests;
