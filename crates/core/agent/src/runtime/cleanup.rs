//! Bounded joined cleanup and preservation of primary failure evidence.

use crate::runtime::terminal::actor_panic_error;
use crate::{AgentError, AgentErrorKind};
use futures_util::FutureExt;
use std::future::Future;
use std::panic::AssertUnwindSafe;

/// Stops `owner`'s jobs as its session exits. Natively a local stop blocks,
/// so it runs on the blocking pool, where a runner's stop waits for the
/// runner on a thread of its own; a wasm32 host cannot block, and its only
/// sessions are a runner's, so the stop is awaited in place.
///
/// # Errors
///
/// The stop's failure, or `None` when the blocking task did not join.
pub(super) async fn stop_session_exit_jobs(
    sessions: plakous_tools::JoinedProcessSessions,
    owner: String,
) -> Result<(), Option<plakous_tools::ExecutionBackendError>> {
    #[cfg(not(target_arch = "wasm32"))]
    if !plakous_tools::internal::awaits_runner_in_place(&sessions) {
        return crate::executor::spawn_blocking(move || {
            plakous_tools::internal::stop_jobs_for_owner(
                &sessions,
                &owner,
                plakous_tools::JobStopReason::SessionExit,
                SESSION_EXIT_GRACE,
            )
        })
        .await
        .map_err(|_| None)?
        .map_err(Some);
    }
    stop_session_exit_jobs_awaited(&sessions, &owner)
        .await
        .map_err(Some)
}

/// The grace a session exit gives each job's process group.
const SESSION_EXIT_GRACE: std::time::Duration = std::time::Duration::from_millis(200);

/// [`stop_session_exit_jobs`] awaiting a runner in place, as a wasm32 or
/// validated native host does.
pub(super) async fn stop_session_exit_jobs_awaited(
    sessions: &plakous_tools::JoinedProcessSessions,
    owner: &str,
) -> Result<(), plakous_tools::ExecutionBackendError> {
    plakous_tools::internal::stop_jobs_for_owner_awaited(
        sessions,
        owner,
        plakous_tools::JobStopReason::SessionExit,
        SESSION_EXIT_GRACE,
    )
    .await
}

pub(super) fn error_with_cleanup_disposition(
    primary: AgentError,
    cleanup: &[AgentError],
) -> AgentError {
    if cleanup.is_empty() {
        return primary;
    }
    let mut distinct = Vec::new();
    for error in cleanup {
        let message = error.message();
        let already_reported = message == primary.message()
            || primary.message().split("; ").any(|clause| {
                message == clause
                    || message == clause.rsplit_once(": ").map_or(clause, |(_, leaf)| leaf)
            });
        if !already_reported && !distinct.contains(&message) {
            distinct.push(message);
        }
    }
    // Cleanup can report the same failed release through several ownership
    // layers. Keep OutcomeUnknown, but never recursively wrap that evidence.
    let initiating = if primary.kind() == AgentErrorKind::OutcomeUnknown {
        primary.message().to_owned()
    } else {
        format!(
            "initiating {:?} failure: {}",
            primary.kind(),
            primary.message()
        )
    };
    let message = if distinct.is_empty() {
        initiating
    } else {
        format!("{initiating}; cleanup disposition: {}", distinct.join("; "))
    };
    AgentError::new(AgentErrorKind::OutcomeUnknown, message)
}

pub(super) async fn contain_cleanup_panic<T>(
    future: impl Future<Output = Result<T, AgentError>>,
) -> Result<T, AgentError> {
    AssertUnwindSafe(future)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err(actor_panic_error()))
}

pub(super) fn combine_cleanup_results(
    results: impl IntoIterator<Item = Result<(), AgentError>>,
) -> Result<(), AgentError> {
    let mut errors = results.into_iter().filter_map(Result::err);
    let Some(primary) = errors.next() else {
        return Ok(());
    };
    let cleanup = errors.collect::<Vec<_>>();
    Err(error_with_cleanup_disposition(primary, &cleanup))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cleanup_substring_is_not_the_same_cause() {
        let primary = AgentError::new(AgentErrorKind::Session, "database disk is full");
        let cleanup = AgentError::new(AgentErrorKind::Internal, "disk is full");
        let combined = error_with_cleanup_disposition(primary, &[cleanup]);
        assert_eq!(
            combined.message(),
            "initiating Session failure: database disk is full; cleanup disposition: disk is full"
        );
    }

    #[test]
    fn repeated_full_release_cleanup_retains_uncertainty_without_recursive_causes() {
        let full = AgentError::new(AgentErrorKind::Session, "session store disk is full");
        let first = error_with_cleanup_disposition(full.clone(), &[full.clone(), full.clone()]);
        let second = error_with_cleanup_disposition(first.clone(), &[full, first.clone()]);
        assert_eq!(first, second);
        assert_eq!(second.kind(), AgentErrorKind::OutcomeUnknown);
        assert_eq!(
            second
                .message()
                .matches("session store disk is full")
                .count(),
            1
        );
        let different = AgentError::new(AgentErrorKind::Internal, "worker did not stop");
        let combined = error_with_cleanup_disposition(second, &[different.clone(), different]);
        assert_eq!(combined.message().matches("worker did not stop").count(), 1);
        assert_eq!(
            combined
                .message()
                .matches("session store disk is full")
                .count(),
            1
        );
    }
}
