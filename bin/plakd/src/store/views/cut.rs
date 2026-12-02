//! The offline cut reads predecessor intents without opening a product writer.

use rusqlite::Connection;

use super::{VerifiedSubmissions, intents::read_intents, view_cursor_and_state};
use crate::hosted::runtime::root_standing_from_intents;
use crate::hosted::sessions::projector::{PauseCause, SessionViews};

pub(crate) fn visit_stopped_root_work(
    connection: &Connection,
    mut visit: impl FnMut(&'static str, &str, Option<&str>),
) -> Result<(), String> {
    // Bare paused drafts are portable. Only commands already submitted, work
    // reserved by a workflow, and durable continuation debt block this cut.
    let mut sessions = connection.prepare(
        "SELECT session_id FROM submissions
         UNION SELECT session_id FROM workflow_requests
         UNION SELECT session_id FROM host_intents WHERE kind IN('interrupt_cause','continuation_decision')
         UNION SELECT session_id FROM session_views
         ORDER BY session_id",
    ).map_err(super::unavailable)?;
    let ids = sessions
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(super::unavailable)?;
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
            visit("root_continuations", &id, None);
        }
        for submission in &intents.submissions {
            if !intents.submission_consumed(&submission.command_id, views.state.retained_from)
                && !views.state.deliveries.contains_key(&submission.command_id)
            {
                visit("unsettled_submissions", &id, Some(&submission.command_id));
            }
        }
        for workflow in &intents.workflow_requests {
            if !intents.workflow_consumed(&workflow.operation_id, views.state.retained_from)
                && views
                    .state
                    .workflows
                    .get(&workflow.operation_id)
                    .is_none_or(|completion| completion.settled.is_none())
            {
                visit("pending_root_workflows", &id, Some(&workflow.operation_id));
            }
        }
    }
    Ok(())
}
