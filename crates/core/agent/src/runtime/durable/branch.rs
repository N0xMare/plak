//! Exact branch and rebind preparation.

use crate::feed::{FeedChange, FeedFact, FeedHeadKind, FeedSeq};
use crate::manifest::require_recoverable;
use crate::runtime::AgentBuilder;
use crate::runtime::admission::{recorded_admission_authority, sealed_runtime_admission};
use crate::runtime::build::{
    caller_instructions_match, construction_tool_presentation, harness_plan_component,
    require_same_runner, resolve_construction_harness_plan, runtime_manifest_binding_and_tools,
    stable_prefix_from_effective_configuration, stable_workspace_environment_bytes,
    tool_registry_descriptor,
};
use crate::runtime::checkpoint::io::{StoreCallError, StorePhase, store_call};
use crate::runtime::continuation::{runtime_manifest_error, tool_descriptor_error};
use crate::runtime::control::run_environment;
use crate::runtime::durable::turn_recovery::checkpoint_requires_closed_recovery;
use crate::runtime::durable::{
    DurableBranchMaterial, DurableBranchPublication, DurableBranchRequest,
    DurableBranchRequestIdentity, DurableRebindRequest, DurableRebindToolTransition,
    DurableRuntimeBranchOutcome, DurableSessionAddress, DurableSessionRuntime,
    DurableTargetSelectors, PreparedRebindTarget,
};
use crate::session::row_store::{Commit, FeedRows, ForkSession};
use crate::session::rows::RowDelta;
use crate::tool_runtime::ToolRuntime;
use crate::{
    AgentError, AgentErrorKind, BranchRevision, BranchTransitionMode, CheckpointId, DriverState,
    ForkLineage, ModelRouteBinding, ProducerProvenance, RuntimeCanonicalState, RuntimeLifecycle,
    RuntimeTopology, SessionStoreError, SessionWorkflowId,
};
use plakous_model::{
    BranchId, Clock, Digest, DigestDomain, EffectiveProviderConfigurationId, ModelId, RunId,
    SelectedProviderConfigurationId, SessionId, SystemClock,
};
use plakous_tools::{AlwaysAllowPolicy, ReadOnlyToolPolicy, ToolPolicy};
use std::any::{Any, TypeId};
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::Arc;

impl DurableSessionRuntime {
    /// Creates or exactly recovers one source-preserving ordinary fork.
    #[doc(hidden)]
    pub async fn ordinary_fork(
        &self,
        operation_id: &str,
        source: DurableSessionAddress,
    ) -> Result<DurableRuntimeBranchOutcome, AgentError> {
        self.branch(operation_id, source, DurableBranchRequest::OrdinaryFork)
            .await
    }

    /// Creates or exactly recovers one fork that keeps the source's history
    /// and binding and recompiles everything else from `builder`, instruction
    /// sources included. An unchanged compilation is an exact ordinary fork;
    /// a changed one is a rebind onto the source's own target.
    #[doc(hidden)]
    pub async fn recompiling_fork(
        &self,
        operation_id: &str,
        source: DurableSessionAddress,
        builder: AgentBuilder,
    ) -> Result<DurableRuntimeBranchOutcome, AgentError> {
        self.branch(
            operation_id,
            source,
            DurableBranchRequest::RecompilingFork(Box::new(builder)),
        )
        .await
    }

    /// Creates or exactly recovers one explicitly selected, freshly admitted rebind.
    #[doc(hidden)]
    pub async fn rebind(
        &self,
        operation_id: &str,
        source: DurableSessionAddress,
        protocol: plakous_model::ProtocolId,
        route: plakous_model::RouteId,
        model: ModelId,
        selected_provider_configuration: SelectedProviderConfigurationId,
        effective_provider_configuration: EffectiveProviderConfigurationId,
        account_binding: Digest,
        recompile_target_tools: bool,
        new_line: bool,
        builder: AgentBuilder,
    ) -> Result<DurableRuntimeBranchOutcome, AgentError> {
        self.branch(
            operation_id,
            source,
            DurableBranchRequest::Rebind(Box::new(DurableRebindRequest {
                target: DurableTargetSelectors {
                    protocol,
                    route,
                    model,
                    selected_provider_configuration,
                    effective_provider_configuration,
                    account_binding,
                    tool_transition: if recompile_target_tools {
                        DurableRebindToolTransition::RecompileForTarget
                    } else {
                        DurableRebindToolTransition::PreserveExact
                    },
                },
                builder,
                new_line,
            })),
        )
        .await
    }

    pub(super) async fn branch(
        &self,
        operation_id: &str,
        source: DurableSessionAddress,
        request: DurableBranchRequest,
    ) -> Result<DurableRuntimeBranchOutcome, AgentError> {
        validate_session_operation_id(operation_id)?;
        let own;
        let (advances_line, selectors) = match &request {
            DurableBranchRequest::Rebind(rebind) => (!rebind.new_line, Some(&rebind.target)),
            DurableBranchRequest::OrdinaryFork => (false, None),
            DurableBranchRequest::RecompilingFork(builder) => {
                own = own_target_selectors(builder);
                (false, Some(&own))
            }
        };
        let identity =
            DurableBranchRequestIdentity::new(operation_id, source, advances_line, selectors)?;
        let material = DurableBranchMaterial::new(operation_id)?;
        let target = DurableSessionAddress::new(
            identity.target_session,
            identity.target_branch,
            material.checkpoint_id,
        );
        // The source's feed names the exact publication even after either
        // head advances. Do not compile or reauthenticate an accepted retry.
        if let Some(seq) = self.branch_sequence(source, target, FeedSeq::ZERO).await? {
            let stored = store_call(
                StorePhase::LoadBranch,
                self.store_timeouts.operation,
                self.store.open(target.session_id),
            )
            .await
            .map_err(StoreCallError::into_agent)?;
            if stored.session.state != crate::session::rows::SessionState::Live
                || stored.session.session != target.session_id
                || stored.session.branch != target.branch_id
                || stored.session.durability != self.durability
            {
                return Err(AgentError::from_store(SessionStoreError::IdentityConflict));
            }
            let checkpoint = DriverState::from_rows(&stored)?;
            if let Some(expected) = selectors {
                let mut observed = source_target_selectors(&checkpoint)?;
                observed.tool_transition = expected.tool_transition;
                if &observed != expected {
                    return Err(AgentError::from_store(SessionStoreError::IdentityConflict));
                }
            }
            return Ok(DurableRuntimeBranchOutcome::Published(Box::new(
                DurableBranchPublication {
                    source,
                    target,
                    binding: checkpoint.binding().clone(),
                    feed_seq: Some(seq),
                },
            )));
        }
        let loaded = self.load_exact(source).await?;
        let source_checkpoint = &loaded.checkpoint;
        if checkpoint_requires_closed_recovery(source_checkpoint) {
            return Ok(DurableRuntimeBranchOutcome::RecoveryRequired { address: source });
        }
        require_recoverable(source_checkpoint).map_err(|_| {
            AgentError::new(
                AgentErrorKind::IncompatibleSession,
                "fork source scope is not recoverable by this build",
            )
        })?;
        if let DurableBranchRequest::Rebind(rebind) = &request
            && advances_line
            && !rebind.builder.has_job_host()
        {
            let running = source_checkpoint
                .jobs()
                .with_line_terminals(&loaded.line_terminals)
                .map_err(runtime_manifest_error)?
                .rows()
                .iter()
                .filter(|row| row.terminal.is_none())
                .count();
            if running != 0 {
                return Ok(DurableRuntimeBranchOutcome::RunningJobsWithoutJobHost { running });
            }
        }
        let run_id = RunId::try_from(session_operation_uuid(operation_id, b"branch-run")?)
            .map_err(|error| AgentError::from_identity(&error))?;
        let prepared_target = match request {
            DurableBranchRequest::OrdinaryFork => None,
            DurableBranchRequest::RecompilingFork(builder) => {
                let own = source_target_selectors(source_checkpoint)?;
                Box::pin(prepare_fork_target(
                    source_checkpoint,
                    *builder,
                    own,
                    run_id,
                ))
                .await?
            }
            DurableBranchRequest::Rebind(request) => {
                Some(Box::pin(prepare_rebind_target(source_checkpoint, *request, run_id)).await?)
            }
        };
        let transition = if prepared_target.is_some() {
            BranchTransitionMode::Rebind
        } else {
            BranchTransitionMode::OrdinaryFork
        };
        let target_checkpoint = prepare_branch_checkpoint(
            source_checkpoint,
            &identity,
            material,
            transition,
            prepared_target,
            advances_line.then_some(loaded.line_terminals.as_slice()),
        )?;
        require_recoverable(&target_checkpoint).map_err(|_| {
            AgentError::new(
                AgentErrorKind::IncompatibleSession,
                "fork target scope is not recoverable by this build",
            )
        })?;
        let mut facts = crate::feed::facts::branch_facts(
            identity.workflow_id,
            operation_id,
            transition,
            &target_checkpoint,
        );
        let binding = target_checkpoint.binding_bytes()?;
        let context = target_checkpoint.context_bytes()?;
        let seq = if advances_line {
            if !loaded.line_terminals.is_empty() {
                facts.push(FeedFact::LineJobTerminalsConsumed {
                    line: source_checkpoint.topology().line,
                    generation: source_checkpoint.topology().line_generation,
                    jobs: loaded.line_terminals.iter().map(|row| row.number).collect(),
                });
            }
            let mut rows = target_checkpoint.auxiliary_rows(Some(source_checkpoint))?;
            rows.push(RowDelta::Context(context));
            rows.push(RowDelta::Binding {
                binding,
                branch: target.branch_id,
                line_generation: target_checkpoint.topology().line_generation,
            });
            let commit = Commit {
                session: source.session_id,
                expected: loaded.head,
                id: target.checkpoint_id,
                head_kind: FeedHeadKind::Quiescent,
                next_op: source_checkpoint.ledger().next_op(),
                rows,
                facts,
            };
            self.publish_rows(
                StorePhase::Commit,
                || self.store.commit(commit.clone()),
                target,
                BranchRevision::from_store(target_checkpoint.topology().branch_revision),
            )
            .await?
        } else {
            // History and named state are copied in the store. The target
            // context must replace the source's session-bound affinity in
            // that same transaction, even for an unchanged binding.
            let mut rows = target_checkpoint.auxiliary_rows(None)?;
            rows.retain(|row| matches!(row, RowDelta::Job(_)));
            let fork = ForkSession {
                source: source.session_id,
                expected: loaded.head,
                target: target.session_id,
                branch: target.branch_id,
                genesis: target.checkpoint_id,
                created_at: SystemClock.now(),
                continue_line: false,
                binding: Some(binding),
                context: Some(context),
                rows,
                facts,
            };
            self.publish_rows(
                StorePhase::Fork,
                || self.store.fork(fork.clone()),
                target,
                BranchRevision::INITIAL,
            )
            .await?;
            // The fork receipt names the new session's genesis. Callers
            // consume the Branched record on the source's feed instead.
            self.branch_sequence(source, target, loaded.tail)
                .await?
                .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?
        };
        Ok(DurableRuntimeBranchOutcome::Published(Box::new(
            DurableBranchPublication {
                source,
                target,
                binding: target_checkpoint.binding().clone(),
                feed_seq: Some(seq),
            },
        )))
    }

    async fn branch_sequence(
        &self,
        source: DurableSessionAddress,
        target: DurableSessionAddress,
        mut after: FeedSeq,
    ) -> Result<Option<FeedSeq>, AgentError> {
        loop {
            let page = store_call(
                StorePhase::ReadFeed,
                self.store_timeouts.operation,
                self.store.read_feed(
                    source.session_id,
                    after,
                    NonZeroUsize::new(128).unwrap_or(NonZeroUsize::MIN),
                ),
            )
            .await
            .map_err(StoreCallError::into_agent)?;
            match page {
                FeedRows::BehindRetention { window, .. } => {
                    let cursor = FeedSeq::new(window.retained_from().get().saturating_sub(1));
                    if cursor <= after {
                        return Err(AgentError::from_store(SessionStoreError::corrupt()));
                    }
                    after = cursor;
                }
                FeedRows::Records { records, window } => {
                    if records.is_empty() && after < window.tail() {
                        return Err(AgentError::from_store(SessionStoreError::corrupt()));
                    }
                    for record in records {
                        let header = record.header();
                        if after.checked_next() != Some(header.seq)
                            || header.session_id != source.session_id
                        {
                            return Err(AgentError::from_store(SessionStoreError::corrupt()));
                        }
                        after = header.seq;
                        if let FeedChange::Branched {
                            source: from,
                            target: id,
                            new_head,
                            ..
                        } = header.change
                            && id == target.checkpoint_id
                        {
                            if from.session_id != source.session_id
                                || from.branch_id != source.branch_id
                                || from.checkpoint_id != source.checkpoint_id
                                || new_head != (target.session_id == source.session_id)
                            {
                                return Err(AgentError::from_store(
                                    SessionStoreError::IdentityConflict,
                                ));
                            }
                            return Ok(Some(after));
                        }
                    }
                    if after >= window.tail() {
                        return Ok(None);
                    }
                }
            }
        }
    }
}

impl fmt::Debug for DurableRuntimeBranchOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Published(publication) => formatter
                .debug_tuple("Published")
                .field(publication)
                .finish(),
            Self::RecoveryRequired { address } => formatter
                .debug_struct("RecoveryRequired")
                .field("address", address)
                .finish(),
            Self::RunningJobsWithoutJobHost { running } => formatter
                .debug_struct("RunningJobsWithoutJobHost")
                .field("running", running)
                .finish(),
        }
    }
}

impl DurableBranchPublication {
    /// Returns the sequence of the `Branched` record that published the
    /// target, when the store keeps a feed.
    #[must_use]
    pub const fn feed_seq(&self) -> Option<FeedSeq> {
        self.feed_seq
    }

    /// Returns the unchanged exact source.
    #[must_use]
    pub const fn source(&self) -> DurableSessionAddress {
        self.source
    }

    /// Returns the exact originally published target checkpoint.
    #[must_use]
    pub const fn target(&self) -> DurableSessionAddress {
        self.target
    }

    /// Returns the complete target model/route/account binding.
    #[must_use]
    pub const fn binding(&self) -> &ModelRouteBinding {
        &self.binding
    }
}

impl DurableBranchRequestIdentity {
    pub(in crate::runtime) fn new(
        operation_id: &str,
        source: DurableSessionAddress,
        advances_line: bool,
        target: Option<&DurableTargetSelectors>,
    ) -> Result<Self, AgentError> {
        let workflow = Digest::sha256(
            DigestDomain::ProviderOperation,
            5,
            &[
                b"plakous-agent/session-branch-workflow-v1",
                operation_id.as_bytes(),
            ],
        )
        .map_err(|_| AgentError::new(AgentErrorKind::Identity, "fork workflow identity failed"))?;
        let workflow_id = SessionWorkflowId::new(*workflow.bytes()).map_err(|_| {
            AgentError::new(
                AgentErrorKind::Identity,
                "fork workflow identity was reserved",
            )
        })?;
        let transition_label = match target {
            None => b"ordinary-fork".as_slice(),
            Some(_) => b"rebind".as_slice(),
        };
        let target_protocol = target.map_or(&[][..], |target| target.protocol.as_str().as_bytes());
        let target_route = target.map_or(&[][..], |target| target.route.as_str().as_bytes());
        let target_model = target.map_or(&[][..], |target| target.model.as_str().as_bytes());
        let selected_digest = target.map(|target| target.selected_provider_configuration.digest());
        let effective_digest =
            target.map(|target| target.effective_provider_configuration.digest());
        let target_selected = selected_digest
            .as_ref()
            .map_or(&[][..], |digest| digest.bytes().as_slice());
        let target_effective = effective_digest
            .as_ref()
            .map_or(&[][..], |digest| digest.bytes().as_slice());
        let target_account = target.map_or(&[][..], |target| target.account_binding.bytes());
        let target_tool_transition =
            target.map_or(&[][..], |target| match target.tool_transition {
                DurableRebindToolTransition::PreserveExact => b"preserve-exact".as_slice(),
                DurableRebindToolTransition::RecompileForTarget => {
                    b"recompile-for-target".as_slice()
                }
            });
        let semantic_request = Digest::sha256(
            DigestDomain::RequestPlan,
            6,
            &[
                b"plakous-agent/session-branch-semantic-request-v6",
                operation_id.as_bytes(),
                source.session_id.as_uuid().as_bytes(),
                source.branch_id.as_uuid().as_bytes(),
                source.checkpoint_id.as_uuid().as_bytes(),
                transition_label,
                target_protocol,
                target_route,
                target_model,
                target_selected,
                target_effective,
                target_account,
                target_tool_transition,
            ],
        )
        .map_err(|_| AgentError::new(AgentErrorKind::Identity, "fork request identity failed"))?;
        // The checkpoint identifies the operation. The branch binds that
        // operation to the exact source and requested target, so a changed
        // request cannot claim an earlier publication.
        Ok(Self {
            workflow_id,
            target_branch: BranchId::try_from(uuid::Uuid::from_bytes(crate::derived_id::bytes(
                semantic_request,
            )))
            .map_err(|error| AgentError::from_identity(&error))?,
            target_session: if advances_line {
                source.session_id
            } else {
                SessionId::try_from(session_operation_uuid(operation_id, b"target-session")?)
                    .map_err(|error| AgentError::from_identity(&error))?
            },
        })
    }
}

impl DurableBranchMaterial {
    pub(in crate::runtime) fn new(operation_id: &str) -> Result<Self, AgentError> {
        let entropy = Digest::sha256(
            DigestDomain::CacheAffinity,
            2,
            &[
                b"plakous-agent/session-branch-context-entropy-v1",
                operation_id.as_bytes(),
            ],
        )
        .map_err(|_| AgentError::new(AgentErrorKind::Identity, "fork context identity failed"))?;
        let checkpoint_id =
            CheckpointId::try_from(session_operation_uuid(operation_id, b"target-checkpoint")?)
                .map_err(|error| AgentError::from_identity(&error))?;
        Ok(Self {
            checkpoint_id,
            context_entropy: *entropy.bytes(),
        })
    }
}

const INSTRUCTION_SOURCE_AUTHORITY: &str = "instruction-source authority";

/// A branch target compiled from a builder, with how it relates to its source.
struct CompiledBranchTarget {
    target: PreparedRebindTarget,
    /// Same model binding, account and provider configuration as the source.
    same_binding: bool,
    /// Byte for byte the source's runtime configuration.
    unchanged: bool,
}

async fn prepare_rebind_target(
    source: &DriverState,
    request: DurableRebindRequest,
    run_id: RunId,
) -> Result<PreparedRebindTarget, AgentError> {
    let compiled = compile_branch_target(source, request, run_id, "rebind").await?;
    if compiled.unchanged {
        return Err(AgentError::new(
            AgentErrorKind::InvalidInput,
            "rebind target does not change the exact runtime configuration",
        ));
    }
    Ok(compiled.target)
}

/// The builder's own target, recompiled for it.
fn own_target_selectors(builder: &AgentBuilder) -> DurableTargetSelectors {
    let descriptor = builder.provider_configuration.effective().descriptor();
    DurableTargetSelectors {
        protocol: descriptor.protocol().clone(),
        route: descriptor.route().clone(),
        model: descriptor.requested_model().clone(),
        selected_provider_configuration: builder.provider_configuration.selected_identity(),
        effective_provider_configuration: builder.provider_configuration.effective_identity(),
        account_binding: builder.initial_model_authority.account_binding(),
        tool_transition: DurableRebindToolTransition::RecompileForTarget,
    }
}

/// A fork lands on the latest compilation of its source's own target: the
/// builder's current instruction sources and presentation, the source's
/// history and binding. `None` when that compilation is the source's exactly;
/// otherwise the store records the change as a rebind onto that same target,
/// because an ordinary fork never changes the runtime configuration.
async fn prepare_fork_target(
    source: &DriverState,
    builder: AgentBuilder,
    source_target: DurableTargetSelectors,
    run_id: RunId,
) -> Result<Option<PreparedRebindTarget>, AgentError> {
    let other_target = || {
        AgentError::new(
            AgentErrorKind::InvalidInput,
            "a fork keeps its source's model, account and provider configuration; \
             another target is a rebind",
        )
    };
    let target = own_target_selectors(&builder);
    // The provider configuration identities also cover the tool definitions,
    // so they are compared only after the compilation has named a tool change.
    if target.protocol != source_target.protocol
        || target.route != source_target.route
        || target.model != source_target.model
        || target.account_binding != source_target.account_binding
    {
        return Err(other_target());
    }
    let compiled = compile_branch_target(
        source,
        DurableRebindRequest {
            target: target.clone(),
            builder,
            new_line: true,
        },
        run_id,
        "fork",
    )
    .await?;
    if !compiled.same_binding || target != source_target {
        return Err(other_target());
    }
    Ok((!compiled.unchanged).then_some(compiled.target))
}

/// The source's own target, read from its checkpoint manifest alone.
fn source_target_selectors(source: &DriverState) -> Result<DurableTargetSelectors, AgentError> {
    let manifest = source;
    let binding = manifest.binding();
    let configuration = manifest.provider_configuration();
    let admission =
        recorded_admission_authority(binding.admission(), configuration).map_err(|_| {
            AgentError::new(
                AgentErrorKind::Session,
                "fork source admission evidence does not name its account",
            )
        })?;
    Ok(DurableTargetSelectors {
        protocol: binding.protocol().clone(),
        route: binding.route().clone(),
        model: binding.requested_model().clone(),
        selected_provider_configuration: configuration.selected_identity(),
        effective_provider_configuration: configuration.effective_identity(),
        account_binding: admission.runtime().account_binding(),
        tool_transition: DurableRebindToolTransition::RecompileForTarget,
    })
}

/// `transition` names the caller's transition in a continuity refusal.
async fn compile_branch_target(
    source: &DriverState,
    request: DurableRebindRequest,
    run_id: RunId,
    transition: &str,
) -> Result<CompiledBranchTarget, AgentError> {
    validate_durable_builder(&request.builder)?;
    let descriptor = request
        .builder
        .provider_configuration
        .effective()
        .descriptor();
    if descriptor.protocol() != &request.target.protocol
        || descriptor.route() != &request.target.route
        || descriptor.requested_model() != &request.target.model
    {
        return Err(AgentError::new(
            AgentErrorKind::InvalidInput,
            "rebind selectors disagree with the sealed target model",
        ));
    }
    if request.builder.provider_configuration.selected_identity()
        != request.target.selected_provider_configuration
        || request.builder.provider_configuration.effective_identity()
            != request.target.effective_provider_configuration
        || request.builder.initial_model_authority.account_binding()
            != request.target.account_binding
    {
        return Err(AgentError::new(
            AgentErrorKind::InvalidInput,
            "rebind target authority disagrees with the sealed target runtime",
        ));
    }
    let admission = sealed_runtime_admission(&request.builder).await?;
    let authority =
        recorded_admission_authority(&admission.fact, &request.builder.provider_configuration)
            .map_err(|_| {
                AgentError::new(
                    AgentErrorKind::InvalidInput,
                    "invalid rebind admission evidence",
                )
            })?;
    if authority.runtime().account_binding() != request.target.account_binding {
        return Err(AgentError::new(
            AgentErrorKind::InvalidInput,
            "fresh rebind authority disagrees with the requested account",
        ));
    }
    let environment = run_environment(
        request.builder.workspace.as_ref(),
        run_id,
        request.builder.host_process_options.clone(),
        request.builder.job_config,
        request.builder.runner_backend.as_ref(),
    )?;
    let tools = ToolRuntime::new(
        request.builder.tools.clone(),
        Arc::new(environment),
        Arc::clone(&request.builder.policy),
    );
    let (harness_plan, request_policy, instructions, exposure) =
        resolve_construction_harness_plan(&request.builder, &tools)?;
    let stable_prefix = stable_prefix_from_effective_configuration(
        &request.builder.provider_configuration,
        &request_policy,
        instructions,
        &exposure,
        &harness_plan,
    )?;
    let presentation = construction_tool_presentation(&request.builder, exposure)?;
    let stable_prefix = presentation.request_prefix(stable_prefix)?;
    let observed_at = admission.fact.observed_at();
    let (binding, tool_manifest) = runtime_manifest_binding_and_tools(
        request.builder.model.as_ref(),
        &request.builder.provider_configuration,
        &tools,
        &presentation,
        request.builder.workspace.as_ref(),
        observed_at,
        Some(admission.fact),
    )?;
    let source_manifest = source;
    let source_plan = source_manifest
        .rehydrate_harness_plan()
        .map_err(runtime_manifest_error)?;
    let source_prefix = source_manifest.canonical().stable_prefix();
    let source_tools = source_manifest.tools();
    let target_registry = tool_registry_descriptor(tool_manifest.registry())?;
    let source_registry = tool_registry_descriptor(source_tools.registry())?;
    let target_backend = tools.environment().descriptor().backend();
    #[cfg(test)]
    let target_backend = request
        .builder
        .target_backend
        .as_ref()
        .unwrap_or(target_backend);
    let target_workspace =
        stable_workspace_environment_bytes(&request.builder.workspace, target_backend)?;
    require_same_runner(
        transition,
        source_tools.environment().bytes(),
        target_backend,
    )?;
    let exact_tool_continuity = target_registry
        .interface_identity()
        .map_err(tool_descriptor_error)?
        == source_registry
            .interface_identity()
            .map_err(tool_descriptor_error)?;
    let canonical_tool_continuity = target_registry
        .canonical_authority_identity()
        .map_err(tool_descriptor_error)?
        == source_registry
            .canonical_authority_identity()
            .map_err(tool_descriptor_error)?;
    let tool_continuity = match request.target.tool_transition {
        DurableRebindToolTransition::PreserveExact => exact_tool_continuity,
        DurableRebindToolTransition::RecompileForTarget => canonical_tool_continuity,
    };
    let exact_presentation =
        request.target.tool_transition == DurableRebindToolTransition::PreserveExact;
    // A rebind that recompiles for its target recompiles everything the
    // caller compiled for it, instruction sources (`AGENTS.md`) included: the
    // target is constructed from the files as they are now. Only an exact
    // rebind must keep the source's sources byte for byte.
    let continuity_mismatch = if !tool_continuity {
        Some("canonical tool authority")
    } else if exact_presentation
        && harness_plan.execution_environment_digest() != source_plan.execution_environment_digest()
    {
        Some("execution environment")
    } else if exact_presentation
        && harness_plan.instructions().sources() != source_plan.instructions().sources()
    {
        Some(INSTRUCTION_SOURCE_AUTHORITY)
    } else if !caller_instructions_match(stable_prefix.instructions(), source_prefix.instructions())
    {
        Some("caller instructions")
    } else if exact_presentation && stable_prefix.output() != source_prefix.output() {
        Some("output policy")
    } else if exact_presentation && stable_prefix.tool_choice() != source_prefix.tool_choice() {
        Some("tool-choice policy")
    } else if !source_tools
        .environment()
        .bytes()
        .starts_with(&target_workspace)
    {
        Some("workspace environment")
    } else if tool_manifest.effect_policy() != source_tools.effect_policy()
        || tool_manifest.policy() != source_tools.policy()
    {
        Some("effect policy")
    } else {
        None
    };
    if let Some(mismatch) = continuity_mismatch {
        let remedy = if mismatch == INSTRUCTION_SOURCE_AUTHORITY {
            "; instruction files such as AGENTS.md changed since the source was compiled, and \
             only a rebind that recompiles for its target re-reads them"
        } else {
            ""
        };
        return Err(AgentError::new(
            AgentErrorKind::InvalidInput,
            format!("{transition} changed {mismatch} outside its authority{remedy}"),
        ));
    }
    let source_binding = source_manifest.binding();
    let same_binding = binding.model_binding() == source_binding.model_binding()
        && binding.account().authority() == source_binding.account().authority()
        && binding.account().subject() == source_binding.account().subject()
        && request.builder.provider_configuration.selected_identity()
            == source_manifest.provider_configuration().selected_identity()
        && request.builder.provider_configuration.effective_identity()
            == source_manifest
                .provider_configuration()
                .effective_identity();
    let harness = harness_plan_component(&harness_plan)?;
    let unchanged = same_binding
        && harness == *source_manifest.harness_plan_component()
        && stable_prefix == *source_prefix
        && tool_manifest == *source_tools;
    Ok(CompiledBranchTarget {
        target: PreparedRebindTarget {
            harness,
            provider_configuration: request.builder.provider_configuration.as_ref().clone(),
            stable_prefix,
            binding,
            tools: tool_manifest,
        },
        same_binding,
        unchanged,
    })
}

/// `advance` carries the line's pending job terminals when the target
/// becomes the source line's next head; `None` starts a new line.
fn prepare_branch_checkpoint(
    source: &DriverState,
    identity: &DurableBranchRequestIdentity,
    material: DurableBranchMaterial,
    transition: BranchTransitionMode,
    rebind: Option<PreparedRebindTarget>,
    advance: Option<&[crate::manifest::LineJobTerminal]>,
) -> Result<DriverState, AgentError> {
    let source_manifest = source;
    let source_topology = source_manifest.topology();
    let target_session = identity.target_session;
    let (line, line_generation, jobs) =
        target_line_and_jobs(source_manifest, identity, transition, advance)?;
    let context = match transition {
        BranchTransitionMode::OrdinaryFork => source_manifest.canonical().context().ordinary_fork(
            source_topology.checkpoint_id,
            target_session,
            identity.target_branch,
            material.context_entropy,
        ),
        BranchTransitionMode::Rebind => source_manifest.canonical().context().rebind(
            source_topology.checkpoint_id,
            target_session,
            identity.target_branch,
            material.context_entropy,
        ),
    }
    .map_err(runtime_manifest_error)?;
    let (provenance, harness, provider_configuration, stable_prefix, binding, tools) =
        match (transition, rebind) {
            (BranchTransitionMode::OrdinaryFork, None) => (
                source_manifest.provenance().clone(),
                source_manifest.harness_plan_component().clone(),
                source_manifest.provider_configuration().clone(),
                source_manifest.canonical().stable_prefix().clone(),
                source_manifest.binding().clone(),
                source_manifest.tools().clone(),
            ),
            (BranchTransitionMode::Rebind, Some(target)) => (
                ProducerProvenance::new("plakous-agent", env!("CARGO_PKG_VERSION"), "runtime")
                    .map_err(runtime_manifest_error)?,
                target.harness,
                target.provider_configuration,
                target.stable_prefix,
                target.binding,
                target.tools,
            ),
            (BranchTransitionMode::OrdinaryFork, Some(_))
            | (BranchTransitionMode::Rebind, None) => {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "branch transition target authority is inconsistent",
                ));
            }
        };
    let canonical = RuntimeCanonicalState::new(
        stable_prefix,
        source_manifest.canonical().history().clone(),
        source_manifest.canonical().working().clone(),
        context,
    )
    .map_err(runtime_manifest_error)?;
    DriverState::new(
        provenance,
        RuntimeTopology {
            session_id: target_session,
            branch_id: identity.target_branch,
            checkpoint_id: material.checkpoint_id,
            parent_checkpoint_id: Some(source_topology.checkpoint_id),
            branch_revision: if advance.is_some() {
                source_topology
                    .branch_revision
                    .checked_add(1)
                    .ok_or_else(|| {
                        AgentError::new(
                            AgentErrorKind::Session,
                            "branch revision space was exhausted",
                        )
                    })?
            } else {
                0
            },
            fork: Some(ForkLineage {
                session_id: source_topology.session_id,
                branch_id: source_topology.branch_id,
                checkpoint_id: source_topology.checkpoint_id,
                branch_revision: source_topology.branch_revision,
            }),
            line,
            line_generation,
        },
        RuntimeLifecycle::Quiescent,
        harness,
        provider_configuration,
        canonical,
        binding,
        tools,
        if advance.is_some() {
            source_manifest.ledger().clone()
        } else {
            crate::RuntimeOperationLedger::new(Vec::new(), Vec::new())
                .map_err(runtime_manifest_error)?
        },
        None,
        None,
        jobs,
        source_manifest.named_state().clone(),
        source_manifest.durability(),
    )
    .map_err(runtime_manifest_error)
}

/// The target's line membership and job ledger. A head-advancing target
/// becomes the line's next head: every job row, running or awaiting its
/// notice, continues under it, with the pending line terminals folded in. A
/// fork copies only job numbering; a new-line rebind also keeps notices of
/// exited jobs. Neither takes the source's running processes.
fn target_line_and_jobs(
    source_manifest: &DriverState,
    identity: &DurableBranchRequestIdentity,
    transition: BranchTransitionMode,
    advance: Option<&[crate::manifest::LineJobTerminal]>,
) -> Result<(plakous_model::LineId, u64, crate::manifest::JobLedger), AgentError> {
    let source_topology = source_manifest.topology();
    let target_branch = identity.target_branch;
    let Some(pending) = advance else {
        let line = plakous_model::LineId::started_by(target_branch);
        if transition == BranchTransitionMode::OrdinaryFork {
            return Ok((line, 1, source_manifest.jobs().cleared()));
        }
        return Ok((
            line,
            1,
            source_manifest.jobs().forked(plakous_tools::JobOwner {
                line,
                generation: 1,
                session_id: identity.target_session,
                branch_id: target_branch,
                fence: 1,
            }),
        ));
    };
    let generation = source_topology
        .line_generation
        .checked_add(1)
        .ok_or_else(|| AgentError::new(AgentErrorKind::Session, "line generations exhausted"))?;
    let owner = plakous_tools::JobOwner {
        line: source_topology.line,
        generation,
        session_id: source_topology.session_id,
        branch_id: target_branch,
        fence: 1,
    };
    let jobs = source_manifest
        .jobs()
        .with_line_terminals(pending)
        .map_err(runtime_manifest_error)?;
    Ok((source_topology.line, generation, jobs.handed_off(owner)))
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

pub(super) fn session_operation_uuid(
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

#[cfg(test)]
mod jobs_carry_tests {
    use super::*;

    #[tokio::test]
    async fn fork_starts_a_new_line_and_rebind_hands_the_jobs_to_the_next_head()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = crate::runtime::durable::tests::jobs_carry_fixture::checkpoint().await?;
        let prior = &source;
        for (transition, advance) in [
            (BranchTransitionMode::OrdinaryFork, false),
            (BranchTransitionMode::Rebind, false),
            (BranchTransitionMode::Rebind, true),
        ] {
            let operation = if transition == BranchTransitionMode::OrdinaryFork {
                "fork:jobs-carry"
            } else {
                "rebind:jobs-carry"
            };
            let identity = DurableBranchRequestIdentity::new(
                operation,
                DurableSessionAddress::new(
                    prior.topology().session_id,
                    prior.topology().branch_id,
                    source.id(),
                ),
                advance,
                None,
            )?;
            let target =
                (transition == BranchTransitionMode::Rebind).then(|| PreparedRebindTarget {
                    harness: prior.harness_plan_component().clone(),
                    provider_configuration: prior.provider_configuration().clone(),
                    stable_prefix: prior.canonical().stable_prefix().clone(),
                    binding: prior.binding().clone(),
                    tools: prior.tools().clone(),
                });
            let seeded = prepare_branch_checkpoint(
                &source,
                &identity,
                DurableBranchMaterial::new(operation)?,
                transition,
                target,
                advance.then_some(&[][..]),
            )?;
            let topology = seeded.topology();
            assert_ne!(topology.branch_id, prior.topology().branch_id);
            assert_eq!(seeded.jobs().next_id(), prior.jobs().next_id());
            assert_eq!(
                topology.branch_revision,
                if advance {
                    prior.topology().branch_revision + 1
                } else {
                    0
                }
            );
            assert_eq!(topology.session_id == prior.topology().session_id, advance);
            assert_ne!(
                seeded.canonical().context().affinity(),
                prior.canonical().context().affinity()
            );
            assert!(seeded.provider_state().is_none());
            assert_eq!(seeded.canonical().history(), prior.canonical().history());
            if advance {
                // The same line one generation on, owning every row.
                assert_eq!(topology.line, prior.topology().line);
                assert_eq!(
                    topology.line_generation,
                    prior.topology().line_generation + 1
                );
                assert_eq!(seeded.jobs().rows().len(), 1);
                let row = &seeded.jobs().rows()[0];
                assert_eq!(row.terminal, prior.jobs().rows()[0].terminal);
                assert_eq!(
                    row.owner,
                    plakous_tools::JobOwner {
                        line: topology.line,
                        generation: topology.line_generation,
                        session_id: topology.session_id,
                        branch_id: topology.branch_id,
                        fence: 1,
                    }
                );
            } else if transition == BranchTransitionMode::Rebind {
                assert_eq!(
                    topology.line,
                    plakous_model::LineId::started_by(topology.branch_id)
                );
                assert_eq!(topology.line_generation, 1);
                assert!(prior.jobs().rows()[0].terminal.is_some());
                assert_eq!(seeded.jobs().rows().len(), 1);
                let row = &seeded.jobs().rows()[0];
                assert_eq!(row.terminal, prior.jobs().rows()[0].terminal);
                assert_eq!(row.owner.line, topology.line);
                assert_eq!(row.owner.branch_id, topology.branch_id);
                assert_eq!(row.owner.session_id, topology.session_id);
            } else {
                assert_eq!(
                    topology.line,
                    plakous_model::LineId::started_by(topology.branch_id)
                );
                assert_eq!(seeded.jobs().rows(), []);
            }
            assert_eq!(seeded.named_state(), prior.named_state());
            let rows = seeded.auxiliary_rows(None)?;
            assert!(rows.iter().any(|row| {
                matches!(row, RowDelta::NamedState(crate::session::rows::NamedStateWrite::Put {
                    key, ..
                }) if key == "branch_saved")
            }));
            assert_eq!(
                prior.named_state().get("branch_saved")?,
                Some(serde_json::json!({"exact": [1, 2, 3]}))
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod runner_tests {
    use super::*;

    /// The runner check guards the branch target's compilation itself: a
    /// target on another runner is refused with the typed runner change,
    /// and the same target on the source's runner compiles unchanged.
    #[tokio::test]
    async fn a_branch_target_on_another_runner_is_refused_as_a_runner_change()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, source, [foreign_target, local_target]) =
            crate::runtime::durable::tests::jobs_carry_fixture::source_and_target_builders()
                .await?;
        let mut wire =
            serde_json::to_value(plakous_tools::ExecutionBackendDescriptor::local_runner())?;
        wire["runner_id"] = "build-box".into();
        let foreign: plakous_tools::ExecutionBackendDescriptor = serde_json::from_value(wire)?;
        let request = |builder: AgentBuilder| DurableRebindRequest {
            target: own_target_selectors(&builder),
            builder,
            new_line: false,
        };
        let run_id = RunId::try_from(uuid::Uuid::from_u128(0x5eed))?;
        let refused = Box::pin(compile_branch_target(
            &source,
            request(foreign_target.with_target_backend(foreign)),
            run_id,
            "rebind",
        ))
        .await
        .err()
        .ok_or("a target on another runner compiled")?;
        assert_eq!(
            refused.binding_change(),
            Some(&crate::BindingChange::Runner {
                recorded: "local".to_owned(),
                current: "build-box".to_owned(),
            })
        );
        let compiled = Box::pin(compile_branch_target(
            &source,
            request(local_target),
            run_id,
            "rebind",
        ))
        .await?;
        assert!(compiled.unchanged);
        Ok(())
    }
}
