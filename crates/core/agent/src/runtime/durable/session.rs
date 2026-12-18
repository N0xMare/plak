//! Create, open and shut down exact durable sessions.

use crate::feed::{FeedChange, FeedFact, FeedSeq};
use crate::runtime::admission::sealed_runtime_admission;
use crate::runtime::checkpoint::candidate::segments;
use crate::runtime::checkpoint::io::{StoreCallError, StorePhase, capacity_store_call, store_call};
use crate::runtime::continuation::{RestoredContinuationFrame, decode_restored_continuation};
use crate::runtime::durable::bootstrap::prepare_durable_genesis;
use crate::runtime::durable::turn_recovery::{
    checkpoint_requires_closed_recovery, reopen_closes_working_turn_at,
};
use crate::runtime::durable::{
    DurableGenesisIdentities, DurableOpenVerification, DurableRuntimeOpen, DurableSessionAddress,
    DurableSessionRuntime,
};
use crate::runtime::{Agent, AgentBuilder};
use crate::session::row_store::{Committed, FeedRows, NewSession};
use crate::{AgentError, AgentErrorKind, BranchRevision, SessionStoreError};
use plakous_model::{CanonicalHistory, Digest, DigestDomain};
use plakous_tools::{AlwaysAllowPolicy, ReadOnlyToolPolicy, ToolPolicy};
use std::any::{Any, TypeId};
use std::num::NonZeroUsize;
use std::sync::Arc;

// Lower retained replay with fresh destination authority before any store write.
// Prepared calls are dropped, never dispatched; no carried tool becomes work.
pub(crate) async fn validate_seed_replay(
    builder: &AgentBuilder,
    segments: &[plakous_model::HistorySegment],
) -> Result<(), AgentError> {
    use plakous_model::{
        ContentBlock, ConversationView, ModelPreparationContext, ModelRequest, RequestMetadata,
        ToolResultPart, ValidationMode, WorkingProjection,
    };
    let admission = sealed_runtime_admission(builder).await?;
    let identities = DurableGenesisIdentities::new("validate-carry-replay")?;
    let durability = match builder
        .provider_configuration
        .effective()
        .behavior()
        .local_durability
    {
        plakous_model::LocalDurabilityDisposition::Ephemeral => crate::RuntimeDurability::Disabled,
        plakous_model::LocalDurabilityDisposition::BestEffort => {
            crate::RuntimeDurability::BestEffort
        }
        plakous_model::LocalDurabilityDisposition::DurableRequired => {
            crate::RuntimeDurability::Required
        }
    };
    let checkpoint = prepare_durable_genesis(
        builder,
        identities,
        admission,
        durability,
        CanonicalHistory::default(),
    )?;
    for segment in segments {
        let has_replay = segment
            .items()
            .iter()
            .flat_map(plakous_model::ConversationItem::blocks)
            .any(|b| match b {
                ContentBlock::Reasoning(r) => r.replay().is_some(),
                ContentBlock::Opaque(_) => true,
                ContentBlock::Compaction(c) => c.native_item().is_some(),
                ContentBlock::ToolResult(r) => r
                    .parts()
                    .iter()
                    .any(|p| matches!(p, ToolResultPart::Opaque(_))),
                _ => false,
            });
        if !has_replay {
            continue;
        }
        let metadata = RequestMetadata::for_turn(
            identities.run_id,
            plakous_model::TurnId::try_from(
                builder
                    .ids
                    .next_uuid(builder.clock.now())
                    .map_err(|e| AgentError::from_identity(&e))?,
            )
            .map_err(|e| AgentError::from_identity(&e))?,
            plakous_model::AttemptId::try_from(
                builder
                    .ids
                    .next_uuid(builder.clock.now())
                    .map_err(|e| AgentError::from_identity(&e))?,
            )
            .map_err(|e| AgentError::from_identity(&e))?,
            builder.clock.now(),
        );
        let request = ModelRequest::from_parts(
            checkpoint.canonical().stable_prefix().clone(),
            ConversationView::from_shared(
                CanonicalHistory::new(vec![segment.clone()])
                    .map_err(|e| AgentError::new(AgentErrorKind::InvalidInput, e.to_string()))?,
                WorkingProjection::default(),
            ),
            metadata,
        )
        .map_err(|e| AgentError::new(AgentErrorKind::InvalidInput, e.to_string()))?;
        let plan = builder
            .provider_configuration
            .effective()
            .descriptor()
            .validate_request(request, ValidationMode::Strict)
            .map_err(|e| AgentError::new(AgentErrorKind::InvalidInput, e.to_string()))?;
        let prepared = Arc::clone(&builder.model).prepare_call(
            plan,
            ModelPreparationContext::new(
                builder.initial_model_authority.clone(),
                builder.clock.now(),
            )
            .with_cache_affinity(checkpoint.canonical().context().affinity().clone()),
        );
        prepared.map_err(|e| {
            AgentError::new(
                AgentErrorKind::InvalidInput,
                format!("carried replay refused by destination dialect: {e}"),
            )
        })?;
    }
    Ok(())
}

impl DurableSessionRuntime {
    /// Pure deterministic create address derivation for facade composition.
    ///
    /// # Errors
    /// Returns a typed invalid operation identity failure.
    #[doc(hidden)]
    pub fn genesis_address_for(operation_id: &str) -> Result<DurableSessionAddress, AgentError> {
        validate_session_operation_id(operation_id)?;
        let identities = DurableGenesisIdentities::new(operation_id)?;
        Ok(DurableSessionAddress::new(
            identities.session_id,
            identities.branch_id,
            identities.checkpoint_id,
        ))
    }

    /// Authenticates an accepted deterministic create before rebuilding its runtime.
    /// This is a read-only inspection, not authority to open a mutable head.
    ///
    /// # Errors
    /// Returns store or identity failures; only an absent session means unaccepted.
    pub async fn accepted_create(
        &self,
        operation_id: &str,
    ) -> Result<Option<DurableSessionAddress>, AgentError> {
        let address = Self::genesis_address_for(operation_id)?;
        let page = match store_call(
            StorePhase::ReadFeed,
            self.store_timeouts.operation,
            self.store
                .read_feed(address.session_id, FeedSeq::ZERO, NonZeroUsize::MIN),
        )
        .await
        {
            Ok(page) => page,
            Err(error) if error.is(SessionStoreError::NotFound) => return Ok(None),
            Err(error) => return Err(error.into_agent()),
        };
        if let FeedRows::Records { records, .. } = page
            && let Some(record) = records.first()
            && record.header().session_id == address.session_id
            && record.header().branch_id == address.branch_id
            && record.header().seq == FeedSeq::new(1)
            && matches!(record.header().change, FeedChange::Created { genesis, revision, .. }
                if genesis == address.checkpoint_id && revision == BranchRevision::INITIAL)
            && record.facts().iter().any(|fact| {
                matches!(fact,
                FeedFact::SessionCreated { operation_id: id, .. } if id == operation_id)
            })
        {
            return Ok(Some(address));
        }
        Err(AgentError::from_store(SessionStoreError::IdentityConflict))
    }

    /// A second submission with the same checkpoint id returns the first
    /// publication, even when its acknowledgement was lost.
    pub(super) async fn publish_rows<F>(
        &self,
        phase: StorePhase,
        mut write: impl FnMut() -> F,
        expected: DurableSessionAddress,
        revision: BranchRevision,
    ) -> Result<FeedSeq, AgentError>
    where
        F: Future<Output = Result<Committed, SessionStoreError>>,
    {
        let mut result =
            capacity_store_call(phase, self.store_timeouts.operation, &mut write, || {
                self.store.storage_wait_cancelled()
            })
            .await;
        if result.as_ref().is_err_and(StoreCallError::is_retryable) {
            result = capacity_store_call(phase, self.store_timeouts.operation, write, || {
                self.store.storage_wait_cancelled()
            })
            .await;
        }
        let committed = result.map_err(|error| {
            if error.is_retryable() {
                error.into_ambiguous_agent()
            } else {
                error.into_agent()
            }
        })?;
        if committed.session != expected.session_id
            || committed.branch != expected.branch_id
            || committed.head.checkpoint != expected.checkpoint_id
            || committed.head.revision != revision
            || committed.seq == FeedSeq::ZERO
        {
            return Err(AgentError::from_store(SessionStoreError::corrupt()));
        }
        Ok(committed.seq)
    }

    /// Atomically creates an exact genesis checkpoint and attaches its driver.
    ///
    /// The bounded operation identity deterministically selects the session,
    /// run, and checkpoint identities. Exact repetition recovers the
    /// accepted create receipt; changed model/auth/tools/environment/policy
    /// facts conflict instead of selecting defaults.
    ///
    /// # Errors
    ///
    /// Returns a typed validation, fresh-authority, identity, store, or driver
    /// construction error.
    pub async fn create(
        &self,
        operation_id: &str,
        builder: AgentBuilder,
    ) -> Result<Agent, AgentError> {
        Box::pin(self.create_seeded(operation_id, builder, CanonicalHistory::default())).await
    }

    /// Like [`Self::create`], with `history` as the genesis checkpoint's
    /// committed conversation instead of an empty one.
    ///
    /// Nothing in `history` is replayed, re-executed, or charged. Provider
    /// replay material it carries must already suit `builder`'s account and
    /// model.
    ///
    /// # Errors
    ///
    /// As [`Self::create`], plus a validation error when `history` is not a
    /// valid committed conversation.
    pub async fn create_seeded(
        &self,
        operation_id: &str,
        builder: AgentBuilder,
        history: CanonicalHistory,
    ) -> Result<Agent, AgentError> {
        validate_session_operation_id(operation_id)?;
        validate_durable_builder(&builder)?;
        let admission = sealed_runtime_admission(&builder).await?;
        let identities = DurableGenesisIdentities::new(operation_id)?;
        let checkpoint = prepare_durable_genesis(
            &builder,
            identities,
            admission.clone(),
            self.durability,
            history,
        )?;
        let request = NewSession {
            session: identities.session_id,
            branch: identities.branch_id,
            genesis: identities.checkpoint_id,
            durability: self.durability,
            created_at: admission.fact.observed_at(),
            origin: builder.line_origin.clone(),
            binding: checkpoint.binding_bytes()?,
            context: checkpoint.context_bytes()?,
            items: segments(checkpoint.canonical().history(), None),
            rows: checkpoint.auxiliary_rows(None)?,
            facts: crate::feed::facts::genesis_facts(operation_id, &checkpoint),
        };
        let address = DurableSessionAddress::new(
            identities.session_id,
            identities.branch_id,
            identities.checkpoint_id,
        );
        self.publish_rows(
            StorePhase::Create,
            || self.store.create(request.clone()),
            address,
            BranchRevision::INITIAL,
        )
        .await?;
        // Even a successful retry must use the stored affinity and genesis,
        // not the fresh candidate prepared by this call.
        let loaded = self.load_exact(address).await?;
        if loaded.checkpoint.canonical().history() != checkpoint.canonical().history()
            || loaded.checkpoint.named_state() != checkpoint.named_state()
            || loaded.checkpoint.jobs() != checkpoint.jobs()
        {
            return Err(AgentError::from_store(SessionStoreError::IdentityConflict));
        }
        let bootstrap = self.bootstrap(loaded, admission, false)?;
        Box::pin(builder.build_durable(bootstrap)).await
    }

    /// Opens only the exact named checkpoint or returns recovery-only state.
    ///
    /// # Errors
    ///
    /// Returns a typed stale-address, fresh-authority, compatibility,
    /// store, or driver-construction error. It never opens the latest head by
    /// substitution.
    pub async fn open(
        &self,
        operation_id: &str,
        address: DurableSessionAddress,
        builder: AgentBuilder,
    ) -> Result<DurableRuntimeOpen, AgentError> {
        validate_session_operation_id(operation_id)?;
        validate_durable_builder(&builder)?;
        let loaded = self.load_exact(address).await?;
        // An unfinished turn this open closes itself is not recovery-only:
        // opening it is how it recovers (spec 01 §13.1). Everything else
        // outstanding still is.
        if checkpoint_requires_closed_recovery(&loaded.checkpoint)
            && !reopen_closes_working_turn_at(&loaded.checkpoint, builder.decision_barrier)
        {
            let restorable = match decode_restored_continuation(&loaded.checkpoint) {
                Ok(RestoredContinuationFrame::EffectDecision(effect)) => {
                    builder.clock.now() < effect.decision_expires_at
                }
                Ok(_) => true,
                Err(_) => false,
            };
            if !restorable {
                return Ok(DurableRuntimeOpen::RecoveryRequired {
                    address,
                    retry_after_seconds: None,
                });
            }
        }
        let admission = sealed_runtime_admission(&builder).await?;
        let bootstrap = self.bootstrap(loaded, admission, false)?;
        let agent = Box::pin(builder.build_durable(bootstrap)).await?;
        if let Some(turn) = agent.recovered_turn() {
            return Ok(DurableRuntimeOpen::RestoredWorking { agent, turn });
        }
        if checkpoint_requires_closed_recovery(&agent.checkpoint()) {
            return Err(AgentError::new(
                AgentErrorKind::Internal,
                "restored working runtime omitted its original turn capability",
            ));
        }
        Ok(DurableRuntimeOpen::Opened(agent))
    }

    /// Answers whether [`Self::open`] of this exact quiescent checkpoint would
    /// construct its runtime, without owning the branch.
    ///
    /// It loads the branch, runs the same runtime admission and the same
    /// construction (persisted plan, tools, presentation, environment and
    /// request-prefix comparisons) an open runs, then drops the constructed
    /// runtime. It starts no driver, publishes no recovery
    /// and writes nothing. A head with unsettled work is not verified.
    ///
    /// # Errors
    ///
    /// Returns the typed error the open would return, including
    /// [`AgentError::binding_change`] when a frozen binding input differs.
    pub async fn verify_open(
        &self,
        address: DurableSessionAddress,
        builder: AgentBuilder,
    ) -> Result<DurableOpenVerification, AgentError> {
        validate_durable_builder(&builder)?;
        let loaded = self.load_exact(address).await?;
        if checkpoint_requires_closed_recovery(&loaded.checkpoint) {
            return Ok(DurableOpenVerification::UnsettledWork);
        }
        let admission = sealed_runtime_admission(&builder).await?;
        let bootstrap = self.bootstrap(loaded, admission, true)?;
        drop(crate::runtime::PreparedAgent::new_durable(
            builder, bootstrap,
        )?);
        Ok(DurableOpenVerification::Opens)
    }

    /// Stops the selected semantic backend under the runtime-owned cleanup bound.
    ///
    /// Callers must first join every agent using this backend. Repeated calls
    /// retain the store contract's exact terminal-barrier semantics.
    ///
    /// # Errors
    ///
    /// Returns a typed redaction-safe store or bounded-cleanup failure.
    #[doc(hidden)]
    pub async fn shutdown(self) -> Result<(), AgentError> {
        let report = store_call(
            StorePhase::Shutdown,
            self.store_timeouts.cleanup,
            self.store.shutdown(),
        )
        .await
        .map_err(StoreCallError::into_agent)?;
        if report.is_complete() {
            Ok(())
        } else {
            Err(AgentError::new(
                AgentErrorKind::Session,
                "durable store shutdown retained unresolved checkpoint debt",
            ))
        }
    }
}

pub(in crate::runtime) fn validate_session_operation_id(
    operation_id: &str,
) -> Result<(), AgentError> {
    if operation_id.is_empty()
        || operation_id.len() > 128
        || !operation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
    {
        return Err(AgentError::new(
            AgentErrorKind::InvalidInput,
            "session operation identity is invalid",
        ));
    }
    Ok(())
}

pub(in crate::runtime) fn validate_durable_builder(
    builder: &AgentBuilder,
) -> Result<(), AgentError> {
    builder.config.validate()?;
    let revision = builder.policy.revision();
    let concrete = Any::type_id(builder.policy.as_ref());
    let read_only = ReadOnlyToolPolicy.revision();
    let always_allow = AlwaysAllowPolicy.revision();
    if revision.policy_id() == read_only.policy_id()
        && concrete != TypeId::of::<ReadOnlyToolPolicy>()
        || revision.policy_id() == always_allow.policy_id()
            && concrete != TypeId::of::<AlwaysAllowPolicy>()
    {
        return Err(AgentError::new(
            AgentErrorKind::InvalidInput,
            "reserved tool-policy identity requires its release-owned executable",
        ));
    }
    if builder.instructions.len() > 256 {
        return Err(AgentError::new(
            AgentErrorKind::InvalidInput,
            "agent instruction prefix exceeds the canonical block limit",
        ));
    }
    builder.executor()?;
    Ok(())
}

pub(in crate::runtime) fn session_operation_uuid(
    operation_id: &str,
    role: &[u8],
) -> Result<uuid::Uuid, AgentError> {
    let digest = Digest::sha256(
        DigestDomain::ProviderOperation,
        4,
        &[
            b"plakous-agent/session-operation-v1",
            role,
            operation_id.as_bytes(),
        ],
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::InvalidInput,
            "session operation identity could not be derived",
        )
    })?;
    let bytes = crate::derived_id::bytes(digest);
    Ok(uuid::Uuid::from_bytes(bytes))
}
