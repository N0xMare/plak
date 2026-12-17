use super::feed::{FeedChange, FeedFact, FeedLocator, FeedWorkflowKind, FeedWorkflowOutcome};
use super::{
    AgentCompactSessionOutcome, AgentCompactSessionRequest, AgentCompactionReason,
    AgentSessionEndpointError, AgentSessions, AgentSessionsError, AgentSessionsErrorKind,
    CompactReason, CompactSessionOutcome, CompactSessionRequest, ContextQuery,
    ContextStatusRequest, DurableSessionAddress, SessionBranchKey, SessionContextStatus,
    SessionContextStatusKind, SessionLocator, SessionOperationId, SessionWorkflowUnavailable,
    compaction_pending_user_input, validate_compaction_operation_id,
    validate_compaction_publication,
};

impl AgentSessions {
    /// Returns only descriptor-bound status or a typed refusal; it never
    /// estimates tokens from characters or guesses a model limit.
    ///
    /// # Errors
    ///
    /// Returns typed lookup, stale-locator, integrity, or backend failure.
    pub async fn context_status(
        &self,
        request: ContextStatusRequest,
    ) -> Result<SessionContextStatus, AgentSessionsError> {
        let pending_user_input = match request.query {
            ContextQuery::Current => None,
            ContextQuery::WithPendingUserInput(input) => Some(input),
        };
        let branch = SessionBranchKey::new(request.locator.session_id, request.locator.branch_id);
        let Some(endpoint) = self.drivers.endpoint(branch) else {
            let recovery = self
                .load_exact(request.locator, "detached_context_status")
                .await?
                .recovery_report();
            return Ok(SessionContextStatus {
                operation_id: request.operation_id,
                locator: request.locator,
                kind: recovery.map_or(
                    SessionContextStatusKind::Unavailable(
                        SessionWorkflowUnavailable::ContextStatus,
                    ),
                    SessionContextStatusKind::RecoveryRequired,
                ),
            });
        };
        let kind = match endpoint
            .context_status(
                request.locator.session_id,
                request.locator.branch_id,
                request.locator.checkpoint_id,
                pending_user_input,
            )
            .await
        {
            Ok(status) => SessionContextStatusKind::Available(Box::new(status)),
            Err(AgentSessionEndpointError::Stale {
                session_id,
                branch_id,
                checkpoint_id,
            }) => {
                return Err(AgentSessionsError::stale(SessionLocator::new(
                    session_id,
                    branch_id,
                    checkpoint_id,
                )));
            }
            Err(AgentSessionEndpointError::InvalidInput) => {
                return Err(AgentSessionsError::new(
                    AgentSessionsErrorKind::InvalidInput,
                    "pending user input is not valid canonical text",
                ));
            }
            Err(
                AgentSessionEndpointError::Backpressure
                | AgentSessionEndpointError::Busy
                | AgentSessionEndpointError::Unavailable
                | AgentSessionEndpointError::OutcomeUnknown
                | AgentSessionEndpointError::Rejected { .. },
            ) => SessionContextStatusKind::Unavailable(SessionWorkflowUnavailable::ContextStatus),
        };
        Ok(SessionContextStatus {
            operation_id: request.operation_id,
            locator: request.locator,
            kind,
        })
    }

    /// Requests driver-owned active-model no-tools compaction at the exact head.
    ///
    /// # Errors
    ///
    /// Returns typed lookup, stale-locator, integrity, or backend failure.
    pub async fn compact(
        &self,
        request: CompactSessionRequest,
    ) -> Result<CompactSessionOutcome, AgentSessionsError> {
        let CompactSessionRequest {
            operation_id,
            locator,
            reason,
            qualification,
            runtime,
        } = request;
        validate_compaction_operation_id(&operation_id)?;
        let pending_user_input = compaction_pending_user_input(reason, qualification)?;
        let exact = match self.load_exact(locator, "compaction").await {
            Err(error) if error.kind() == AgentSessionsErrorKind::StaleLocator => {
                return self
                    .settled_compaction(&operation_id, locator)
                    .await?
                    .ok_or(error);
            }
            other => other?,
        };
        if let Some(recovery) = exact.recovery_report() {
            return Ok(CompactSessionOutcome::RecoveryRequired {
                operation_id,
                recovery,
                diagnostic: None,
            });
        }
        let branch = SessionBranchKey::new(locator.session_id, locator.branch_id);
        let Some(endpoint) = self.drivers.endpoint(branch) else {
            return Ok(CompactSessionOutcome::Unavailable {
                operation_id,
                source: locator,
                reason: SessionWorkflowUnavailable::Compaction,
            });
        };
        let reason = match reason {
            CompactReason::Manual => AgentCompactionReason::Manual,
            CompactReason::Scheduled => AgentCompactionReason::Scheduled,
        };
        let outcome = endpoint
            .compact_session(AgentCompactSessionRequest::with_pending_user_input(
                operation_id.as_str().to_owned(),
                locator.session_id,
                locator.branch_id,
                locator.checkpoint_id,
                reason,
                pending_user_input,
                runtime.builder,
            ))
            .await;
        self.map_compact_outcome(operation_id, locator, outcome)
            .await
    }

    // A retry never dispatches. The feed binds the operation to the exact
    // source at admission, then the workflow ID to the closing publication.
    async fn settled_compaction(
        &self,
        operation_id: &SessionOperationId,
        source: SessionLocator,
    ) -> Result<Option<CompactSessionOutcome>, AgentSessionsError> {
        let mut admitted = None;
        let mut failed = None;
        let settled = self
            .find_in_feed(source.session_id, |record| {
                let FeedChange::Advanced {
                    parent, checkpoint, ..
                } = record.header().change
                else {
                    return None;
                };
                if record.header().branch_id != source.branch_id {
                    return None;
                }
                let target = SessionLocator::new(source.session_id, source.branch_id, checkpoint);
                for fact in record.facts() {
                    if let FeedFact::WorkflowAdmitted {
                        workflow_id,
                        operation_id: Some(id),
                        kind: FeedWorkflowKind::Compact { .. },
                    } = fact
                        && parent == source.checkpoint_id
                        && id == operation_id.as_str()
                    {
                        admitted = Some(*workflow_id);
                    }
                    let FeedFact::WorkflowSettled {
                        workflow_id,
                        operation_id: Some(id),
                        kind: FeedWorkflowKind::Compact { .. },
                        outcome,
                    } = fact
                    else {
                        continue;
                    };
                    let primary = Some(*workflow_id) == admitted && id == operation_id.as_str();
                    // A free replacement can follow a definitive failure only
                    // on the exact head that recorded it.
                    let prior = SessionLocator::new(source.session_id, source.branch_id, parent);
                    let replacement = failed == Some(prior)
                        && id.strip_suffix(":placeholders") == Some(operation_id.as_str());
                    match outcome {
                        FeedWorkflowOutcome::Compacted {
                            source: from,
                            target: to,
                            ..
                        } if feed_address(*to) == target
                            && ((primary && feed_address(*from) == source)
                                || (replacement && feed_address(*from) == prior)) =>
                        {
                            return Some(CompactSessionOutcome::Compacted {
                                operation_id: operation_id.clone(),
                                source,
                                target,
                                summary: None,
                                feed_seq: None,
                            });
                        }
                        FeedWorkflowOutcome::Failed { .. } if primary => failed = Some(target),
                        FeedWorkflowOutcome::Abandoned { .. } if primary => {
                            return Some(CompactSessionOutcome::Abandoned {
                                operation_id: operation_id.clone(),
                                source,
                                target,
                            });
                        }
                        _ => {}
                    }
                }
                None
            })
            .await?;
        Ok(settled.or_else(|| {
            failed.map(|target| CompactSessionOutcome::Failed {
                operation_id: operation_id.clone(),
                source,
                target,
                diagnostic: None,
            })
        }))
    }

    pub(super) async fn map_compact_outcome(
        &self,
        operation_id: SessionOperationId,
        locator: SessionLocator,
        outcome: Result<AgentCompactSessionOutcome, AgentSessionEndpointError>,
    ) -> Result<CompactSessionOutcome, AgentSessionsError> {
        Ok(match outcome {
            Ok(AgentCompactSessionOutcome::Compacted {
                source,
                target,
                summary,
                feed_seq,
                ..
            }) => {
                if source != locator.checkpoint_id
                    && let Some(CompactSessionOutcome::Compacted {
                        target: settled, ..
                    }) = self.settled_compaction(&operation_id, locator).await?
                    && settled.checkpoint_id == target
                {
                    return Ok(CompactSessionOutcome::Compacted {
                        operation_id,
                        source: locator,
                        target: settled,
                        summary,
                        feed_seq,
                    });
                }
                let raw_source =
                    DurableSessionAddress::new(locator.session_id, locator.branch_id, source);
                let raw_target =
                    DurableSessionAddress::new(locator.session_id, locator.branch_id, target);
                let (source, target) =
                    validate_compaction_publication(locator, raw_source, raw_target)?;
                CompactSessionOutcome::Compacted {
                    operation_id,
                    source,
                    target,
                    summary,
                    feed_seq,
                }
            }
            Ok(AgentCompactSessionOutcome::NotNeeded) => CompactSessionOutcome::NotNeeded {
                operation_id,
                source: locator,
            },
            Ok(AgentCompactSessionOutcome::NoEligibleRange) => {
                CompactSessionOutcome::NoEligibleRange {
                    operation_id,
                    source: locator,
                }
            }
            Ok(AgentCompactSessionOutcome::Failed {
                checkpoint,
                diagnostic,
                ..
            }) => CompactSessionOutcome::Failed {
                operation_id,
                source: locator,
                target: SessionLocator::new(locator.session_id, locator.branch_id, checkpoint),
                diagnostic,
            },
            Ok(AgentCompactSessionOutcome::RecoveryRequired {
                checkpoint,
                diagnostic,
            }) => CompactSessionOutcome::RecoveryRequired {
                operation_id,
                recovery: self
                    .load_recovery_required(SessionLocator::new(
                        locator.session_id,
                        locator.branch_id,
                        checkpoint,
                    ))
                    .await?,
                diagnostic,
            },
            Ok(AgentCompactSessionOutcome::Unavailable)
            | Err(
                AgentSessionEndpointError::Backpressure | AgentSessionEndpointError::Unavailable,
            ) => CompactSessionOutcome::Unavailable {
                operation_id,
                source: locator,
                reason: SessionWorkflowUnavailable::Compaction,
            },
            Err(AgentSessionEndpointError::Busy) => {
                return Err(AgentSessionsError::new(
                    AgentSessionsErrorKind::Busy,
                    "compaction cannot start while another compaction is already in progress",
                ));
            }
            Err(AgentSessionEndpointError::OutcomeUnknown) => {
                return Err(AgentSessionsError::new(
                    AgentSessionsErrorKind::OutcomeUnknown,
                    "compaction reply was lost or its admitted outcome is unknown; consult the change feed",
                ));
            }
            Err(AgentSessionEndpointError::Rejected { reason }) => {
                return Err(AgentSessionsError::new(
                    AgentSessionsErrorKind::InvalidInput,
                    reason,
                ));
            }
            Err(AgentSessionEndpointError::Stale {
                session_id,
                branch_id,
                checkpoint_id,
            }) => {
                return Err(AgentSessionsError::stale(SessionLocator::new(
                    session_id,
                    branch_id,
                    checkpoint_id,
                )));
            }
            Err(AgentSessionEndpointError::InvalidInput) => {
                return Err(AgentSessionsError::new(
                    AgentSessionsErrorKind::InvalidInput,
                    "compaction runtime or request was rejected for this exact source",
                ));
            }
        })
    }
}

fn feed_address(locator: FeedLocator) -> SessionLocator {
    SessionLocator::new(locator.session_id, locator.branch_id, locator.checkpoint_id)
}
