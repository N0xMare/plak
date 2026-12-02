//! The offline cut reads predecessor intents without opening a product writer.

use rusqlite::Connection;

use super::{VerifiedSubmissions, intents::read_intents, view_cursor_and_state};
use crate::hosted::runtime::root_standing_from_intents;
use crate::hosted::sessions::projector::{PauseCause, SessionViews};

#[derive(Default)]
pub(crate) struct StoppedRootWork {
    pub(crate) continuations: usize,
    pub(crate) submissions: usize,
    pub(crate) workflows: usize,
}

pub(crate) fn stopped_root_work(connection: &Connection) -> Result<StoppedRootWork, String> {
    // Bare paused drafts are portable. Only commands already submitted, work
    // reserved by a workflow, and durable continuation debt block this cut.
    let mut sessions = connection.prepare(
        "SELECT session_id FROM submissions
         UNION SELECT session_id FROM workflow_requests
         UNION SELECT session_id FROM host_intents WHERE kind IN('interrupt_cause','continuation_decision')
         UNION SELECT session_id FROM session_views",
    ).map_err(super::unavailable)?;
    let ids = sessions
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(super::unavailable)?;
    let mut work = StoppedRootWork::default();
    for id in ids {
        let id = id.map_err(super::invalid)?;
        let intents = read_intents(connection, &mut VerifiedSubmissions::default(), &id, false)?;
        let mut views = SessionViews::empty();
        if let Some((cursor, state)) = view_cursor_and_state(connection, &id)? {
            views.cursor = cursor;
            views.state = state;
        }
        let standing = root_standing_from_intents(&intents, &views);
        if standing.is_continuing()
            || (standing == crate::hosted::runtime::RootStanding::Clear
                && matches!(
                    views.pause_cause(&intents),
                    Some(PauseCause::RecoveryRequired { .. })
                ))
        {
            work.continuations += 1;
        }
        work.submissions += intents
            .submissions
            .iter()
            .filter(|submission| {
                !intents.submission_consumed(&submission.command_id, views.state.retained_from)
                    && !views.state.deliveries.contains_key(&submission.command_id)
            })
            .count();
        work.workflows += intents
            .workflow_requests
            .iter()
            .filter(|workflow| {
                !intents.workflow_consumed(&workflow.operation_id, views.state.retained_from)
                    && views
                        .state
                        .workflows
                        .get(&workflow.operation_id)
                        .is_none_or(|completion| completion.settled.is_none())
            })
            .count();
    }
    Ok(work)
}
