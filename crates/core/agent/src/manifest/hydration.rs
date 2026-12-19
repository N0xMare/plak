//! The session's binding and context columns and its independently mutable rows.

use std::collections::BTreeMap;
use std::sync::Arc;

use plakous_model::{
    CanonicalHistory, CheckpointId, CompiledProviderConfiguration, ProviderState,
    ProviderStateKind, StableRequestPrefix, WorkingProjection,
};
use serde::{Deserialize, Serialize};

use super::{
    DriverState, ForkLineage, JobLedger, JobRow, LiveRoot, ModelRouteBinding, NamedState,
    ProducerProvenance, ReconstructiveComponent, RuntimeCanonicalState, RuntimeContextState,
    RuntimeLifecycle, RuntimeOperationLedger, RuntimeTopology, StateError, ToolBindings, json,
    parse,
};
use crate::runtime::operation_record::working_lifecycle_for_root;
use crate::session::rows::{JobRow as StoredJob, JobWrite, NamedStateWrite, OpenedRows, RowDelta};
use crate::{AgentError, AgentErrorKind, SessionStoreError};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionBinding {
    provenance: ProducerProvenance,
    harness_plan: ReconstructiveComponent,
    provider_configuration: CompiledProviderConfiguration,
    prefix: StableRequestPrefix,
    binding: ModelRouteBinding,
    tools: ToolBindings,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionContext {
    parent: Option<CheckpointId>,
    fork: Option<ForkLineage>,
    context: RuntimeContextState,
    working: WorkingProjection,
    // The retired interpreter observation slot. It is always null; it stays
    // until the next format cut so stored context bytes do not change.
    interpreter: Option<()>,
    // A consumed job leaves no row, but its number must never be reused.
    next_job: u32,
}

fn incompatible(error: StateError) -> AgentError {
    match error {
        StateError::InvalidNamedState(_) | StateError::IntegrityMismatch => corrupt(),
        other => AgentError::new(AgentErrorKind::IncompatibleSession, other.to_string()),
    }
}

fn corrupt() -> AgentError {
    AgentError::from_store(SessionStoreError::corrupt())
}

impl DriverState {
    pub(crate) fn binding_bytes(&self) -> Result<Vec<u8>, AgentError> {
        json(&SessionBinding {
            provenance: self.provenance.clone(),
            harness_plan: self.harness_plan.clone(),
            provider_configuration: self.provider_configuration.clone(),
            prefix: self.canonical.stable_prefix.clone(),
            binding: self.binding.clone(),
            tools: self.tools.clone(),
        })
        .map_err(incompatible)
    }

    pub(crate) fn context_bytes(&self) -> Result<Vec<u8>, AgentError> {
        json(&SessionContext {
            parent: self.topology.parent_checkpoint_id,
            fork: self.topology.fork,
            context: self.canonical.context.clone(),
            working: self.canonical.working.clone(),
            interpreter: None,
            next_job: self.jobs.next_id(),
        })
        .map_err(incompatible)
    }

    /// Rebuilds a driver from one transactional read. This neither revalidates
    /// external authority nor authorizes continuing a working root.
    pub fn from_rows(rows: &OpenedRows) -> Result<Self, AgentError> {
        let session = &rows.session;
        let binding: SessionBinding = parse(&session.binding).map_err(incompatible)?;
        let context: SessionContext = parse(&session.context).map_err(incompatible)?;
        let topology = RuntimeTopology {
            session_id: session.session,
            branch_id: session.branch,
            checkpoint_id: session.head.checkpoint,
            parent_checkpoint_id: context.parent,
            branch_revision: session.head.revision.get(),
            fork: context.fork,
            line: session.line,
            line_generation: session.line_generation,
        };
        let history = CanonicalHistory::new(rows.history.clone()).map_err(|_| corrupt())?;
        let mut current = rows.provider_state.iter().filter(|row| {
            row.epoch == session.history_epoch && row.covered <= history.item_count() as u64
        });
        let provider_state = match (current.next(), current.next()) {
            (None, None) => None,
            (Some(row), None) => {
                let kind = ProviderStateKind::new(&row.kind).map_err(|_| corrupt())?;
                Some(
                    ProviderState::new(kind, row.version, row.state.as_slice())
                        .map_err(|_| corrupt())?,
                )
            }
            _ => return Err(corrupt()),
        };
        let canonical =
            RuntimeCanonicalState::new(binding.prefix, history, context.working, context.context)
                .map_err(incompatible)?;
        let (ledger, expired_commands) = RuntimeOperationLedger::from_rows(rows)?;
        let lifecycle = match &rows.open_root {
            None => RuntimeLifecycle::Quiescent,
            // An in-turn compaction can own the last outstanding obligation.
            // The recovery verdict reconciles it with the admitted turn.
            Some(open) => working_lifecycle_for_root(open.root.root, &ledger)?,
        };
        let mut jobs = Vec::with_capacity(rows.jobs.len());
        for stored in &rows.jobs {
            let job: JobRow = parse(&stored.record).map_err(incompatible)?;
            if job.number != stored.job {
                return Err(corrupt());
            }
            jobs.push(job);
        }
        let jobs = JobLedger::new(context.next_job, jobs).map_err(incompatible)?;
        let mut values = BTreeMap::new();
        for (key, bytes) in &rows.named_state {
            if values
                .insert(key.clone(), Arc::from(bytes.as_slice()))
                .is_some()
            {
                return Err(corrupt());
            }
        }
        let named = NamedState::from_values(values).map_err(incompatible)?;
        let mut state = Self::new(
            binding.provenance,
            topology,
            lifecycle,
            binding.harness_plan,
            binding.provider_configuration,
            canonical,
            binding.binding,
            binding.tools,
            ledger,
            provider_state,
            jobs,
            named,
            session.durability,
        )
        .map_err(incompatible)?;
        state.expired_commands = expired_commands;
        Ok(state
            .with_history_epoch(session.history_epoch)
            .with_open_root(rows.open_root.as_ref().map(|open| {
                LiveRoot {
                    row: open.root.clone(),
                    attempts: open
                        .attempts
                        .iter()
                        .filter_map(|row| match row.phase {
                            crate::session::rows::AttemptPhase::Prepared { op, .. } => Some(op),
                            _ => None,
                        })
                        .collect(),
                }
            })))
    }

    pub(crate) fn auxiliary_rows(&self, prior: Option<&Self>) -> Result<Vec<RowDelta>, AgentError> {
        let mut rows = Vec::new();
        if let Some(old) = prior {
            rows.extend(
                old.expired_commands
                    .iter()
                    .cloned()
                    .map(RowDelta::ForgetCommand),
            );
        }
        let old_jobs = prior.map_or(&[][..], |state| state.jobs.rows());
        for job in old_jobs {
            if !self.jobs.rows().iter().any(|new| new.number == job.number) {
                rows.push(RowDelta::Job(JobWrite::Remove(job.number)));
            }
        }
        for job in self.jobs.rows() {
            if !old_jobs.contains(job) {
                rows.push(RowDelta::Job(JobWrite::Put(StoredJob {
                    job: job.number,
                    record: json(job).map_err(incompatible)?,
                    // Out-of-turn evidence is read separately at bootstrap.
                    terminal: None,
                })));
            }
        }
        // Release capacity before adding replacement keys to a full map.
        let values = self.named_state.values();
        if let Some(old) = prior {
            for key in old.named_state.values().keys() {
                if !values.contains_key(key) {
                    rows.push(RowDelta::NamedState(NamedStateWrite::Remove {
                        key: key.clone(),
                    }));
                }
            }
        }
        for (key, value) in values {
            if prior.and_then(|old| old.named_state.values().get(key)) != Some(value) {
                rows.push(RowDelta::NamedState(NamedStateWrite::Put {
                    key: key.clone(),
                    value: value.to_vec(),
                }));
            }
        }
        Ok(rows)
    }
}
