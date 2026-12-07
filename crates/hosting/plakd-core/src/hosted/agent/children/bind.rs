//! Binding a spawned child to a real session: creation, startup and the child runtime binding.

use crate::hosted::account::VerticalRoute as _;
use super::{
    AgentSessionsError, ApiTopologyParent, Arc, AttachedCodingSession, ChildAssignmentStartKind,
    ChildReopenErrorKind, ChildStartFailure, ChildStartup, ChildStartupStage, CommandId,
    CompositionSelection, CreateSessionOutcome, CreateSessionRequest, Duration, Future,
    LiveRelease, ModelId, NativeSubscriptionError, OutputBoundDisposition, Path, PathBuf, Pin,
    ProductAgentSpec, SessionOperationId, SessionRuntimeBinding, SessionToolFence, SpawnBindError,
    SpawnParent, coding_session_runtime_binding_for, frozen_parent_composition,
    occupancy_session_fence, product_subscription_request_limits, prompt_agent_tier,
    prompt_composition, release_startup, require_reconstructed_coding_projection,
    selected_coding_provider_configuration_with_processing_tier, spawn_child_composition,
    spawn_parent_tree_id, spawn_roster_composition, spawn_roster_processing_tier,
    start_child_turn_owned,
};

/// `storage_low` once the shared store's fill has reached the mark where child
/// agents' new work stops (spec 03 §10.1).
fn refuse_past_children_mark(
    fill: crate::hosted::storage_pressure::StoreFill,
) -> Result<(), crate::hosted::agent_tree::TopologyError> {
    if !fill.children_stopped() {
        return Ok(());
    }
    Err(crate::hosted::agent_tree::TopologyError::new(
        crate::orchestration::protocol::TopologyErrorCode::StorageLow,
        format!(
            "spawning is unavailable: {}; finish this work without new agents and tell the operator the session store needs reclaiming; do not delete files or retry",
            fill.children_refusal()
        ),
    ))
}

/// Why no child turn starts while the host holds admission for an upgrade
/// (spec 03 §10.1). Nothing was spawned or delivered.
pub(in crate::hosted::agent) const UPGRADE_HOLD_REFUSAL: &str = "no new agent turn starts while the host holds admission for a planned upgrade; nothing was spawned or delivered; finish this turn without new agent work and send it again after the upgrade";

pub(in crate::hosted::agent) struct ProductChildSessionBinder {
    pub(in crate::hosted::agent) parent: SpawnParent,
}

impl ProductChildSessionBinder {
    pub(in crate::hosted::agent) fn admit_spawn(
        &self,
        caller_id: &str,
        request: &crate::orchestration::protocol::SpawnAgentRequest,
    ) -> Result<(), crate::hosted::agent_tree::TopologyError> {
        if self.parent.state_roots().admission_hold().held() {
            return Err(crate::hosted::agent_tree::TopologyError::new(
                crate::orchestration::protocol::TopologyErrorCode::Capacity,
                UPGRADE_HOLD_REFUSAL,
            ));
        }
        if let crate::hosted::session_store::StorageAdmission::Refused(_) = self
            .parent
            .state_roots()
            .session_records()
            .storage_admission()
        {
            return Err(crate::hosted::agent_tree::TopologyError::new(
                crate::orchestration::protocol::TopologyErrorCode::StorageLow,
                "spawning is unavailable: the operator's storage is below the admission floor; do not delete files or retry",
            ));
        }
        // The process's last reading of the shared store, at most one host
        // poll old; `admit_binding` reads it again before anything is bound.
        if let Some(fill) = self.parent.state_roots().last_store_fill() {
            refuse_past_children_mark(fill)?;
        }
        let tree_id = spawn_parent_tree_id(&self.parent);
        let Some(runtime) = crate::hosted::topology_runtime::lookup(tree_id) else {
            return Ok(());
        };
        runtime.read(|tree| {
            // Spawn authority is the caller's epoch.
            let Some(binding) = tree.caller_epoch(caller_id)?.binding(&request.template) else {
                return Err(crate::hosted::agent_tree::TopologyError::new(
                    crate::orchestration::protocol::TopologyErrorCode::TemplateUnknown,
                    "template is not in this tree epoch's roster",
                ));
            };
            if !binding.account.is_empty()
                && crate::hosted::runtime::oauth_provider_for_account(&binding.account).is_none()
                && !binding
                    .account
                    .parse::<crate::hosted::account::AccountRef>()
                    .is_ok_and(|account| {
                        account.vertical() == crate::hosted::account::Vertical::OpenRouter
                    })
                && crate::hosted::binding::PlatformProvider::for_account(&binding.account).is_none()
            {
                return Err(crate::hosted::agent_tree::TopologyError::new(
                    crate::orchestration::protocol::TopologyErrorCode::SchemaMismatch,
                    "template account is not a supported tree account",
                ));
            }
            Ok(())
        })?
    }

    pub(in crate::hosted::agent) fn admit_binding<'a>(
        &'a self,
        template: &'a crate::orchestration::protocol::TemplateName,
        binding: &'a crate::hosted::orchestration::RosterBinding,
    ) -> Pin<
        Box<dyn Future<Output = Result<(), crate::hosted::agent_tree::TopologyError>> + Send + 'a>,
    > {
        Box::pin(async move {
            // A fresh reading: the spawn may come long after the last one.
            if let Some(fill) = self.parent.state_roots().read_store_fill().await {
                refuse_past_children_mark(fill)?;
            }
            let Some(provider) =
                crate::hosted::runtime::oauth_provider_for_account(&binding.account)
            else {
                return Ok(());
            };
            let refusal = |state: plakous_host_protocol::refusal::ChildCredentialState| {
                let detail = match state {
                    plakous_host_protocol::refusal::ChildCredentialState::Unavailable => {
                        "is not signed in and Ready"
                    }
                    plakous_host_protocol::refusal::ChildCredentialState::CheckUnavailable => {
                        "could not be checked"
                    }
                };
                crate::hosted::agent_tree::TopologyError::new(
                    crate::orchestration::protocol::TopologyErrorCode::ModelNotAdmitted,
                    format!(
                        "template {template} binds account {}, which {detail}; no agent was spawned; choose another template or restore usable credentials",
                        binding.account
                    ),
                ).with_advice(plakous_host_protocol::refusal::RefusalAdvice::ChildCredential { template: template.to_string(), account: plakous_host_protocol::notice_remedy::AccountTarget::from_account(&binding.account), state })
            };
            let subscriptions = self
                .parent
                .state_roots()
                .native_subscriptions_for(&binding.account.parse().map_err(|_| {
                    refusal(plakous_host_protocol::refusal::ChildCredentialState::CheckUnavailable)
                })?)
                .map_err(|_| {
                    refusal(plakous_host_protocol::refusal::ChildCredentialState::CheckUnavailable)
                })?;
            match subscriptions.admit_for_dispatch(provider).await {
                Ok(_) => Ok(()),
                Err(NativeSubscriptionError::CredentialUnavailable) => Err(refusal(
                    plakous_host_protocol::refusal::ChildCredentialState::Unavailable,
                )),
                Err(_) => Err(refusal(
                    plakous_host_protocol::refusal::ChildCredentialState::CheckUnavailable,
                )),
            }
        })
    }

    pub(in crate::hosted::agent) fn bind(
        &self,
        start: crate::hosted::agent_tree_tools::SpawnStart,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<crate::hosted::agent_tree_tools::SpawnBound, SpawnBindError>>
                + Send
                + '_,
        >,
    > {
        let parent = self.parent.clone();
        Box::pin(async move {
            let runtime = crate::hosted::topology_runtime::lookup(spawn_parent_tree_id(&parent))
                .ok_or_else(|| SpawnBindError::Refused("topology hub is not attached".into()))?;
            let agent_id = start.spawned.agent_id.clone();
            let deadline = tokio::time::Instant::now() + SPAWN_MATERIALIZE_TIMEOUT;
            let startup = tokio::time::timeout_at(deadline, runtime.reserve_startup(&agent_id))
                .await
                .unwrap_or_else(|_| Err("child startup admission deadline exceeded".into()))
                .map_err(|message| SpawnBindError::RecoveryRequired {
                    stage: ChildStartupStage::Admitting,
                    message,
                })?;
            let mut caller = StartupCaller::new(runtime.clone(), agent_id.clone(), startup.clone());
            let worker_startup = startup.clone();
            let worker_runtime = runtime.clone();
            let mut worker = StartupWorker::new(runtime.clone(), agent_id.clone(), startup.clone());
            let task = runtime.driver().spawn_release_owner(async move {
                let result = async {
                    let created =
                        match Box::pin(create_spawned_child_session(&parent, &start, deadline))
                            .await
                        {
                            Ok(created) => created,
                            Err(error) => {
                                worker_runtime
                                    .finish_startup(
                                        &agent_id,
                                        &worker_startup,
                                        LiveRelease {
                                            feed: None,
                                            locator: None,
                                            failure: match &error {
                                                SpawnBindError::Refused(_) => None,
                                                SpawnBindError::RecoveryRequired {
                                                    message,
                                                    ..
                                                } => Some(message.clone()),
                                            },
                                        },
                                    )
                                    .await;
                                return Err(error);
                            }
                        };
                    start_spawned_child(&parent, start, created, &worker_startup, &worker_runtime)
                        .await
                        .map_err(|failure| match failure {
                            ChildStartFailure::Refused(message) => {
                                SpawnBindError::Refused(message.into())
                            }
                            ChildStartFailure::Failed(message)
                            | ChildStartFailure::HoldEndedAfterAdmission(message)
                            | ChildStartFailure::SlotOccupied(message) => {
                                SpawnBindError::RecoveryRequired {
                                    stage: worker_startup.stage(),
                                    message,
                                }
                            }
                        })
                }
                .await;
                worker.finish().await;
                result
            });
            match tokio::time::timeout_at(deadline, task).await {
                Ok(Ok(Ok(bound))) => {
                    caller.disarm();
                    Ok(bound)
                }
                Ok(Ok(Err(error))) => {
                    caller.disarm();
                    Err(error)
                }
                Ok(Err(_)) => {
                    caller.disarm();
                    Err(SpawnBindError::RecoveryRequired {
                        stage: startup.stage(),
                        message: "child startup owner failed; session outcome requires recovery"
                            .into(),
                    })
                }
                Err(_) => Err(SpawnBindError::RecoveryRequired {
                    stage: startup.stage(),
                    message: format!(
                        "child startup exceeded {}s; cancellation requested and owner retained for late acknowledgement and release",
                        SPAWN_MATERIALIZE_TIMEOUT.as_secs()
                    ),
                }),
            }
        })
    }
}

// Unlike the caller guard, this guard ends ownership only after the worker
// ends. Exact-reservation checking makes the fallback harmless after transfer.
pub(super) struct StartupWorker {
    pub(super) runtime: Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
    pub(super) agent_id: String,
    pub(super) startup: ChildStartup,
    armed: bool,
}

impl StartupWorker {
    pub(super) fn new(
        runtime: Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
        agent_id: String,
        startup: ChildStartup,
    ) -> Self {
        Self {
            runtime,
            agent_id,
            startup,
            armed: true,
        }
    }

    pub(super) fn failure() -> LiveRelease {
        LiveRelease {
            feed: None,
            locator: None,
            failure: Some("child startup owner ended without finishing".into()),
        }
    }

    pub(super) async fn finish(&mut self) {
        self.runtime
            .finish_startup(&self.agent_id, &self.startup, Self::failure())
            .await;
        self.armed = false;
    }
}

impl Drop for StartupWorker {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::error!(target: "plak.topology", agent_id = %self.agent_id,
                "startup owner dropped without a runtime; cleanup cannot be spawned");
            return;
        }
        let runtime = self.runtime.clone();
        let agent_id = self.agent_id.clone();
        let startup = self.startup.clone();
        self.runtime.driver().spawn_release_owner(async move {
            runtime
                .finish_startup(&agent_id, &startup, Self::failure())
                .await;
        });
    }
}

// Dropping a nested tool future also requests cancellation. The worker itself
// is a release owner that neither its caller nor tree shutdown aborts: an
// acknowledgement may still arrive after its caller left.
pub(super) struct StartupCaller {
    pub(super) runtime: Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
    pub(super) agent_id: String,
    pub(super) startup: ChildStartup,
    armed: bool,
}

impl StartupCaller {
    pub(super) fn new(
        runtime: Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
        agent_id: String,
        startup: ChildStartup,
    ) -> Self {
        Self {
            runtime,
            agent_id,
            startup,
            armed: true,
        }
    }
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartupCaller {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.startup.request_cancel();
        let stage = self.startup.stage();
        let runtime = self.runtime.clone();
        let agent_id = self.agent_id.clone();
        let startup = self.startup.clone();
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::error!(target: "plak.topology", agent_id = %self.agent_id,
                "startup caller dropped without a runtime; cleanup cannot be spawned");
            return;
        }
        self.runtime.driver().spawn_release_owner(async move {
            let left = startup.clone();
            let _ = runtime
                .record_then_apply(&agent_id, move |tree| {
                    left.record_retirement_failure(
                        tree,
                        format!(
                            "child startup caller left at {stage:?}; cancellation and release remain owned"
                        ),
                    )
                    .map(|_| ())
                })
                .await;
            runtime.cancel_startup(&agent_id, &startup).await;
        });
    }
}

/// The account a spawned child binds for its card (spec 03 §2.1). A named
/// reference is already frozen. A kind resolves through the tree's root line
/// head: the root kind is that head's account, any other kind its stored
/// choice, else the product's best-effort fill. A store read failure or a
/// kind nothing fills refuses the spawn; nothing falls back.
pub(in crate::hosted::agent) async fn spawn_account(
    parent: &SpawnParent,
    card: &str,
) -> Result<String, String> {
    let Ok(card_ref) = card.parse::<crate::hosted::account::AccountRef>() else {
        return Ok(card.to_owned());
    };
    if card_ref.is_named() {
        return Ok(card_ref.to_string());
    }
    let inputs = parent.child_inputs();
    let head = inputs
        .state_roots
        .session_records()
        .root_line_head(inputs.tree_id)
        .map_err(|error| format!("the session's account choices could not be read: {error}"))?
        .ok_or_else(|| {
            "the session's account choices could not be read: the tree has no root session"
                .to_owned()
        })?;
    let kind = card_ref.vertical();
    let filled = if let Some(account) = head.chosen_account(kind) {
        Some(account)
    } else {
        match parent
            .state_roots()
            .roster_source()
            .fill_spawn_account(kind.as_str())
        {
            Some(read) => {
                crate::hosted::off_loop::await_read("plak-spawn-account", read, || None).await
            }
            None => None,
        }
    };
    let filled = filled.ok_or_else(|| {
        format!(
            "no {} account is chosen for this session; choose one before spawning",
            kind.as_str()
        )
    })?;
    let account = filled
        .parse::<crate::hosted::account::AccountRef>()
        .ok()
        .filter(|account| account.vertical() == kind)
        .ok_or_else(|| {
            format!(
                "the session's {} account choice has the wrong kind",
                kind.as_str()
            )
        })?;
    Ok(account.to_string())
}

/// Creates the child session and starts its assignment turn in one step.
///
/// The spawn brief is the child's first prompt; nothing else ever delivers it
/// (mail `delegate` is refused). A child that cannot start returns the reason
/// here and the spawn tool fails it closed, so the tree never carries a
/// `running` node with no turn behind it.
/// A child session `create` produced, before its first turn starts.
pub(in crate::hosted::agent) struct CreatedChild {
    attached: AttachedCodingSession,
    tree_id: String,
    start_kind: ChildAssignmentStartKind,
    attach_started: std::time::Instant,
}

/// Runs on the retained startup owner. A caller deadline never drops a
/// potentially admitted session creation operation.
pub(in crate::hosted::agent) async fn create_spawned_child_session(
    parent: &SpawnParent,
    start: &crate::hosted::agent_tree_tools::SpawnStart,
    deadline: tokio::time::Instant,
) -> Result<CreatedChild, SpawnBindError> {
    let attach_started = std::time::Instant::now();
    let spawned = &start.spawned;
    let tree_id = parent.child_inputs().tree_id.to_owned();
    let operation_id = spawn_child_operation_id(&tree_id, &spawned.agent_id)?;
    let fence = occupancy_session_fence(start.tier);
    let account = Some(start.account.as_str()).filter(|account| !account.is_empty());
    let start_kind = ChildAssignmentStartKind::from_composition(prompt_composition(
        spawn_child_start_composition(parent, &spawned.agent_id, account)?,
    ))?;
    let runtime = child_session_runtime_binding(
        parent,
        &spawned.agent_id,
        &start.path,
        account,
        Some(start.tuple_id.as_str()),
        start.effort.as_deref(),
        false,
        fence,
        // A child being spawned is new; nothing was created under an earlier
        // bound, so it takes the figure its route attests now.
        None,
        Some(deadline),
    )
    .await
    .map_err(|error| SpawnBindError::Refused(error.host_failure()))?;
    let sessions = parent
        .state_roots()
        .child_runtime_sessions()
        .map_err(|_| "plak runtime service is unavailable".to_owned())?;
    let created = match sessions
        .create(CreateSessionRequest::new(operation_id.clone(), runtime))
        .await
    {
        Ok(created) => created,
        Err(error) => {
            let nothing_created = matches!(sessions.accepted_create(&operation_id).await, Ok(None));
            return Err(child_create_failure(&error, nothing_created));
        }
    };
    match created {
        CreateSessionOutcome::Created { session, .. } => {
            let locator = session.locator();
            let attached = AttachedCodingSession {
                // A child session is new; nothing was created earlier.
                output_bound_rederived: None,
                reachability_probe: None,
                sessions: Arc::clone(&sessions),
                opened: Some(session),
                recovered_turn: None,
                locator,
                topology_owner: None,
            };
            Ok(CreatedChild {
                attached,
                tree_id,
                start_kind,
                attach_started,
            })
        }
        _ => Err(SpawnBindError::RecoveryRequired {
            stage: ChildStartupStage::Creating,
            message: "child session creation requires operation recovery".into(),
        }),
    }
}

/// A child-session create refused for store capacity created nothing, so the
/// spawn is a definite refusal rather than a stranded child. Any other refused
/// create is a definite refusal too when the exact accepted-create lookup
/// proved no session exists (`nothing_created`) and the refusal is one that
/// can settle a never-created spawn
/// ([`ChildReopenErrorKind::settles_never_created`]): construction refused
/// before it wrote anything, so there is no session outcome for recovery to
/// settle. A session the create left behind, a lookup that failed, or a
/// storage or lease refusal leaves the outcome to recovery.
///
/// The proof relies on the lookup running on the same `AgentSessions`
/// instance, after the refused create returned: the instance's store serves
/// one caller's operations in order, so the lookup observes any genesis the
/// create committed. A store reached through a different instance, or a lookup
/// issued concurrently with the create, would prove nothing.
pub(super) fn child_create_failure(
    error: &AgentSessionsError,
    nothing_created: bool,
) -> SpawnBindError {
    if let Some(message) = crate::hosted::storage_pressure::sessions_storage_pressure(
        error,
        &format!("child session could not be created: {error}"),
    ) {
        return SpawnBindError::Refused(
            crate::hosted::CliFailure::new(message)
                .with_optional_remedy(
                    crate::hosted::storage_pressure::sessions_remedy(error).as_ref(),
                )
                .host_failure(),
        );
    }
    let message = format!(
        "child session could not be created ({:?}): {error}",
        error.kind()
    );
    if nothing_created && ChildReopenErrorKind::of(error).settles_never_created() {
        return SpawnBindError::Refused(
            crate::hosted::CliFailure::new(message)
                .with_optional_remedy(
                    crate::hosted::storage_pressure::sessions_remedy(error).as_ref(),
                )
                .host_failure(),
        );
    }
    SpawnBindError::RecoveryRequired {
        stage: ChildStartupStage::Creating,
        message,
    }
}

/// Starts the assignment turn on a created child session. Any refusal here
/// releases the session before reporting.
async fn start_spawned_child(
    parent: &SpawnParent,
    start: crate::hosted::agent_tree_tools::SpawnStart,
    created: CreatedChild,
    startup: &ChildStartup,
    runtime: &crate::hosted::topology_runtime::ProductTopologyRuntime,
) -> Result<crate::hosted::agent_tree_tools::SpawnBound, ChildStartFailure> {
    let CreatedChild {
        attached,
        tree_id,
        start_kind,
        attach_started,
    } = created;
    let spawned = start.spawned;
    if let Some(session) = attached.opened.as_ref()
        && let Err(error) = require_reconstructed_coding_projection(session)
    {
        release_startup(runtime, &spawned.agent_id, startup, attached).await;
        return Err(error.failure.message().into());
    }
    {
        {
            let session_locator = attached.locator().to_string();
            if let (Some(session_id), Some(tree_id), Some(node_id)) = (
                crate::hosted::product_observation::session_id_from_text(&tree_id),
                crate::hosted::product_observation::BoundedText64::new(&tree_id),
                crate::hosted::product_observation::BoundedText64::new(&spawned.agent_id),
            ) {
                parent.state_roots().emit_product(
                    crate::hosted::product_observation::ProductObservation::TreeNodeAttached {
                        at: crate::hosted::product_observation::wall_timestamp(),
                        session_id,
                        tree_id,
                        node_id,
                        parent_node_id: None,
                        elapsed: attach_started.elapsed(),
                    },
                );
            }
            let (template, workspace_path) = runtime
                .read(|tree| {
                    let node = tree.node(&spawned.agent_id).ok()?;
                    let template = node.template.as_ref().map_or_else(
                        || "unknown".to_owned(),
                        |template| template.as_str().to_owned(),
                    );
                    let workspace_path = tree
                        .workspace(&node.workspace_id)
                        .filter(|row| {
                            row.mode != crate::orchestration::protocol::WorkspaceMode::Inherit
                        })
                        .map(|_| node.path.display().to_string());
                    Some((template, workspace_path))
                })
                .ok()
                .flatten()
                .unwrap_or_else(|| ("unknown".to_owned(), None));
            let prompt = assignment_start_prompt(
                start_kind,
                &template,
                start.tier,
                &start.description,
                &start.prompt,
                &start.output_schema_json,
                start.turn_token,
                None,
                workspace_path.as_deref(),
            );
            let command_id =
                match CommandId::new(format!("plak:spawn-start:{tree_id}:{}", spawned.agent_id)) {
                    Ok(command_id) => command_id,
                    Err(error) => {
                        release_startup(runtime, &spawned.agent_id, startup, attached).await;
                        return Err(error.to_string().into());
                    }
                };
            let turn_id = start_child_turn_owned(
                runtime,
                &spawned.agent_id,
                attached,
                command_id,
                super::turns::ChildCommand::fresh(
                    prompt,
                    crate::hosted::driver::ledger::CommandKind::Start,
                ),
                startup,
            )
            .await?;
            Ok(crate::hosted::agent_tree_tools::SpawnBound {
                durably_registered: true,
                session_locator,
                turn_id: Some(turn_id.to_string()),
            })
        }
    }
}

/// Caller ceiling for creation, assignment acknowledgement and registration.
/// The independent owner continues cancellation and release after this bound.
pub(super) const SPAWN_MATERIALIZE_TIMEOUT: Duration = Duration::from_secs(120);

/// The account/model/effort row a spawned node is already bound to.
///
/// Every path that drives a child after its spawn — the mail-delivered
/// assignment Start and the session reopen — must bind what the node was
/// spawned with, not what a caller happens to pass, and both read it from the
/// same three columns.
pub struct ChildBoundBind {
    /// The account the node was spawned with.
    pub account: Option<String>,
    /// The exact tuple it was spawned with.
    pub tuple_id: Option<String>,
    /// The effort it was spawned with.
    pub effort: Option<String>,
}

impl ChildBoundBind {
    /// The bind three columns of one node.
    #[must_use]
    pub fn of(node: &crate::hosted::agent_tree::NodeRecord) -> Self {
        Self {
            account: Some(node.account.clone()).filter(|value| !value.is_empty()),
            tuple_id: Some(node.tuple_id.clone()).filter(|value| !value.is_empty()),
            effort: node.effort.clone().filter(|value| !value.is_empty()),
        }
    }
}

/// The composition the child's Start prompt is written for.
///
/// This used to be read off a full `spawned_child_spec`, which is the native
/// OAuth path only: an `OpenRouter` child (including `OpenRouter`
/// children of `OpenRouter` hub roots) was refused here with "spawn child
/// account is not a supported native OAuth account" before
/// `child_session_runtime_binding` ever got to route it to the `OpenRouter`
/// branch. Building the spec twice also doubled the OAuth status, catalog, and
/// provider-resolution round trips on every spawn. Resolve the one field the
/// Start prompt needs instead, on the same two branches the binding uses.
///
/// # Errors
/// Refuses missing or inconsistent frozen account/composition facts or unavailable
/// child-route admission.
pub fn spawn_child_start_composition(
    parent: &SpawnParent,
    agent_id: &str,
    account: Option<&str>,
) -> Result<CompositionSelection, String> {
    let tree_id = spawn_parent_tree_id(parent).to_owned();
    let account = account.filter(|value| !value.is_empty());
    if account
        .and_then(|account| account.parse::<crate::hosted::account::AccountRef>().ok())
        .is_some_and(|account| account.vertical() == crate::hosted::account::Vertical::OpenRouter)
        || account
            .and_then(crate::hosted::binding::PlatformProvider::for_account)
            .is_some()
    {
        return frozen_openrouter_child_pin(&tree_id, agent_id)
            .map(|(composition, _protocol)| composition);
    }
    let parent_composition =
        frozen_parent_composition(&tree_id, agent_id).unwrap_or(parent.child_inputs().composition);
    let roster_composition = spawn_roster_composition(&tree_id, agent_id);
    let target_account = account
        .map(str::to_owned)
        .ok_or_else(|| "spawn child account is missing".to_string())?;
    let selection: crate::hosted::account::AccountRef = target_account
        .parse()
        .map_err(|error: crate::hosted::capabilities::AccountAdmissionError| error.to_string())?;
    let target_provider = selection
        .vertical()
        .capability()
        .native_provider()
        .ok_or_else(|| {
            format!(
                "spawn child account {target_account} is neither a supported native OAuth account \
                 nor openrouter"
            )
        })?;
    spawn_child_composition(parent_composition, target_provider, roster_composition)
}

/// Deterministic runtime create identity for a child of a persisted tree.
///
/// # Errors
/// The combined tree and child selector is not a valid operation identity.
#[doc(hidden)]
pub fn spawn_child_operation_id(
    tree_id: &str,
    agent_id: &str,
) -> Result<SessionOperationId, String> {
    // Tact child ids are tree-local (`c1`). The create operation must be too,
    // or a second tree's spawn revalidates the first tree's child session.
    SessionOperationId::new(format!("plak:spawn:{tree_id}:{agent_id}"))
        .map_err(|_| "child spawn operation identity is invalid".to_owned())
}

pub(in crate::hosted::agent) fn child_plan_state_authority(
    tree_id: &str,
    agent_id: &str,
) -> Result<String, String> {
    let authority = format!("{tree_id}.{agent_id}");
    let identity = format!("plak.session.{authority}");
    if identity.len() > 72 {
        return Err("child plan-state authority identity exceeds the portable bound".into());
    }
    Ok(authority)
}

pub(in crate::hosted::agent) async fn child_session_runtime_binding(
    parent: &SpawnParent,
    agent_id: &str,
    path: &str,
    account: Option<&str>,
    tuple_id: Option<&str>,
    effort: Option<&str>,
    opening_durable_session: bool,
    fence: SessionToolFence,
    // The per-request output bound a child being reopened was created with.
    // `None` for a new child. See `ProductOpenRouterSpec::created_output_bound`:
    // a reopened child is compiled with its own created bound for exactly the
    // same reason a reopened root is, because the same prefix, projection and
    // admission gates compare the same identity.
    created_output_bound: Option<OutputBoundDisposition>,
    startup_deadline: Option<tokio::time::Instant>,
) -> crate::hosted::CliResult<SessionRuntimeBinding> {
    // A new child uses current construction inputs, never a parent's reopen pin.
    let mut scoped_parent = parent.clone();
    let parent_roots = parent.state_roots();
    let tree_id = spawn_parent_tree_id(parent);
    let read_placement = |tree: &crate::hosted::agent_tree::ProductAgentTree| {
        tree.nodes()
            .get(agent_id)
            .map(|node| node.placement.runner_id.clone())
    };
    let placement = if let Some(runtime) = crate::hosted::topology_runtime::lookup(tree_id) {
        runtime
            .read(read_placement)
            .map_err(|error| crate::hosted::CliFailure::recovery_required(error.message))?
    } else {
        parent_roots
            .tree_store()?
            .load(tree_id)
            .map_err(|error| crate::hosted::CliFailure::recovery_required(error.detail))?
            .and_then(|stored| read_placement(stored.rows()))
    };
    let mut roots = match placement {
        Some(ref id) => parent_roots.for_child_runner(id.as_deref())?,
        None => parent_roots.clone(),
    };
    if !opening_durable_session {
        roots = roots.without_reopen_artifact();
    }
    let crossed = placement
        .as_ref()
        .is_some_and(|id| *id != parent_roots.selected_runner_id());
    match &mut scoped_parent {
        SpawnParent::Native(spec) => {
            spec.state_roots = roots;
            if crossed {
                spec.workspace_root = PathBuf::from(path);
            }
        }
        SpawnParent::Api(spec) => {
            spec.state_roots = roots;
            if crossed {
                spec.workspace_root = PathBuf::from(path);
            }
        }
    }
    let parent = &scoped_parent;
    parent
        .state_roots()
        .child_runtime_factory()
        .bind(super::runtime_factory::ChildRuntimeRequest {
            parent,
            agent_id,
            path,
            account,
            tuple_id,
            effort,
            opening_durable_session,
            fence,
            created_output_bound,
            startup_deadline,
        })
        .await
}

pub(super) async fn production_child_runtime(
    request: super::runtime_factory::ChildRuntimeRequest<'_>,
) -> crate::hosted::CliResult<SessionRuntimeBinding> {
    let super::runtime_factory::ChildRuntimeRequest {
        parent,
        agent_id,
        path,
        account,
        tuple_id,
        effort,
        opening_durable_session,
        fence,
        created_output_bound,
        startup_deadline,
    } = request;
    let account = account.filter(|value| !value.is_empty());
    if account
        .and_then(|account| account.parse::<crate::hosted::account::AccountRef>().ok())
        .is_some_and(|account| account.vertical() == crate::hosted::account::Vertical::OpenRouter)
        || account
            .and_then(crate::hosted::binding::PlatformProvider::for_account)
            .is_some()
    {
        return openrouter_child_runtime_binding(
            created_output_bound,
            parent,
            agent_id,
            path,
            account,
            tuple_id,
            effort,
            opening_durable_session,
            fence,
        )
        .await;
    }
    let child = spawned_child_spec(
        parent,
        agent_id,
        path,
        account,
        tuple_id,
        effort,
        startup_deadline,
    )
    .await?;
    let mut sink = Vec::new();
    coding_session_runtime_binding_for(
        child,
        &mut sink,
        opening_durable_session,
        fence,
        crate::hosted::topology_runtime::TopologyHubAttach::LookupOnly,
        &mut None,
    )
    .await
}

pub(in crate::hosted::agent) async fn openrouter_child_runtime_binding(
    created_output_bound: Option<OutputBoundDisposition>,
    parent: &SpawnParent,
    agent_id: &str,
    path: &str,
    account: Option<&str>,
    tuple_id: Option<&str>,
    effort: Option<&str>,
    opening_durable_session: bool,
    fence: SessionToolFence,
) -> crate::hosted::CliResult<SessionRuntimeBinding> {
    let tree_id = spawn_parent_tree_id(parent);
    let account = account.ok_or_else(|| "API child account is missing".to_owned())?;
    let model = tuple_id
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "API child model is missing".to_owned())?;
    let (composition, protocol) = frozen_openrouter_child_pin(tree_id, agent_id)?;
    let selected: crate::hosted::account::AccountRef = account.parse()?;
    let target = if selected.vertical() == crate::hosted::account::Vertical::OpenRouter {
        crate::hosted::binding::ApiTarget::OpenRouter {
            wire: crate::hosted::binding::WireBinding::resolve(protocol).resolved,
            account: selected,
        }
    } else {
        let provider = selected
            .vertical()
            .capability()
            .platform_provider()
            .ok_or_else(|| "API child account is unsupported".to_owned())?;
        if protocol != crate::hosted::binding::ProtocolSelection::Auto
            && crate::hosted::binding::WireBinding::resolve(protocol).resolved
                != provider.protocol()
        {
            return Err("API child protocol does not match its exact account".into());
        }
        crate::hosted::binding::ApiTarget::Platform {
            provider,
            account: selected,
        }
    };
    let inputs = parent.child_inputs();
    let child_path = PathBuf::from(path);
    let workspace_root = child_session_workspace_root(
        inputs.workspace_root,
        &child_path,
        inputs.state_roots.workspace_probe().as_ref(),
    )?;
    let selected_effort = crate::hosted::runtime::effort_from_record(effort)?;
    let child = ApiTopologyParent {
        root_profile: None,
        created_output_bound,
        // The tree host wakes every child on its tracked work (spec 03 §5.2).
        prompt_host_facts: plakous_host_protocol::PromptHostFacts { host_wakes: true },
        product_home: inputs.product_home.map(Path::to_path_buf),
        tool_selection: frozen_child_tool_selection(tree_id, agent_id)?,
        workspace_root,
        cwd: child_path,
        plan_state_authority: child_plan_state_authority(tree_id, agent_id)?,
        composition,
        topology_tree_id: Some(tree_id.to_owned()),
        topology_caller_id: Some(agent_id.to_owned()),
        state_roots: inputs.state_roots.clone(),
        model: model.to_owned(),
        effort: selected_effort,
        target,
        scheduled_compaction: inputs.scheduled_compaction,
        max_model_rounds: inputs.max_model_rounds,
        topology_enabled: inputs.topology_enabled,
        continue_after_loss: false,
    };
    Box::pin(crate::hosted::agent::build::api_session_runtime_binding(
        &child,
        opening_durable_session,
        fence,
        None,
    ))
    .await
    .map(|prepared| prepared.runtime)
}

/// A child's optional tools: its own frozen card's list, never its
/// parent's, with its own epoch's frozen tables. A node with no template, or
/// a card outside its epoch, has none.
pub(in crate::hosted::agent) fn frozen_child_tool_selection(
    tree_id: &str,
    agent_id: &str,
) -> Result<crate::hosted::tool_plan::NodeToolSelection, String> {
    let Some(runtime) = crate::hosted::topology_runtime::lookup(tree_id) else {
        return Ok(crate::hosted::tool_plan::NodeToolSelection::default());
    };
    runtime
        .read(|tree| {
            let Some(binding) = tree
                .node(agent_id)
                .ok()
                .and_then(|node| node.template.as_ref())
                .and_then(|template| tree.epoch_of(agent_id)?.binding(template))
            else {
                return Ok(crate::hosted::tool_plan::NodeToolSelection::default());
            };
            let tool_sections = tree
                .epoch_of(agent_id)
                .map_or_default(|epoch| epoch.tool_sections.clone());
            let selection = crate::hosted::tool_plan::TemplateToolSelection::parse(&binding.tools)
                .map_err(|error| format!("child template {} tools: {error}", binding.template))?;
            Ok(crate::hosted::tool_plan::NodeToolSelection {
                selection,
                tool_sections,
                mcp_tools: None,
            })
        })
        .map_err(|error| error.message)?
}

pub(in crate::hosted::agent) fn frozen_openrouter_child_pin(
    tree_id: &str,
    agent_id: &str,
) -> Result<
    (
        CompositionSelection,
        crate::hosted::binding::ProtocolSelection,
    ),
    String,
> {
    let runtime = crate::hosted::topology_runtime::lookup(tree_id)
        .ok_or_else(|| "topology hub is not attached; cannot bind OpenRouter child".to_owned())?;
    runtime
        .read(|tree| {
            let node = tree.node(agent_id).map_err(|error| error.message)?;
            let template = node
                .template
                .as_ref()
                .ok_or_else(|| "OpenRouter child has no template".to_owned())?;
            let binding = tree
                .epoch_of(agent_id)
                .and_then(|epoch| epoch.binding(template))
                .ok_or_else(|| "OpenRouter child template is not in this tree epoch".to_owned())?;
            // A direct API child binds the composition its enrolled row admits.
            if let Some(provider) =
                crate::hosted::binding::PlatformProvider::for_account(&binding.account)
            {
                let composition = crate::hosted::platform::api_composition(
                    provider,
                    &node.tuple_id,
                    binding
                        .composition
                        .map_or(CompositionSelection::FollowCatalog, Into::into),
                )?;
                return Ok((
                    composition,
                    binding
                        .protocol
                        .map_or(crate::hosted::binding::ProtocolSelection::Auto, Into::into),
                ));
            }
            openrouter_frozen_pin(
                binding.composition.map(Into::into),
                binding.protocol.map(Into::into),
            )
        })
        .map_err(|error| error.message)?
}

pub(in crate::hosted::agent) fn openrouter_frozen_pin(
    composition: Option<CompositionSelection>,
    protocol: Option<crate::hosted::binding::ProtocolSelection>,
) -> Result<
    (
        CompositionSelection,
        crate::hosted::binding::ProtocolSelection,
    ),
    String,
> {
    let composition = composition.unwrap_or(CompositionSelection::FollowCatalog);
    if composition == CompositionSelection::NativePtc {
        return Err(format!(
            "OpenRouter class pin: {}",
            crate::hosted::binding::OPENROUTER_NATIVE_PTC_REFUSAL
        ));
    }
    Ok((
        composition,
        protocol.unwrap_or(crate::hosted::binding::ProtocolSelection::Auto),
    ))
}

/// Reconstruct a child's exact session specification from its frozen parent and roster facts.
///
/// # Errors
/// Refuses missing frozen roster/parent facts, unavailable exact credentials or
/// model/tool construction failures.
pub async fn spawned_child_spec(
    parent: &SpawnParent,
    agent_id: &str,
    path: &str,
    account: Option<&str>,
    tuple_id: Option<&str>,
    effort: Option<&str>,
    startup_deadline: Option<tokio::time::Instant>,
) -> crate::hosted::CliResult<ProductAgentSpec> {
    let inputs = parent.child_inputs();
    let tree_id = inputs.tree_id.to_owned();
    let state_roots = inputs.state_roots.clone();
    let parent_composition =
        frozen_parent_composition(&tree_id, agent_id).unwrap_or(inputs.composition);
    let child_path = PathBuf::from(path);
    let workspace_root = child_session_workspace_root(
        inputs.workspace_root,
        &child_path,
        inputs.state_roots.workspace_probe().as_ref(),
    )?;
    let account = account.filter(|value| !value.is_empty());
    let tuple_id = tuple_id.filter(|value| !value.is_empty());
    let effort = effort.filter(|value| !value.is_empty());
    let target_account = account
        .map(str::to_owned)
        .or_else(|| {
            crate::hosted::topology_runtime::lookup(&tree_id).and_then(|runtime| {
                runtime
                    .read(|tree| {
                        tree.node(agent_id)
                            .ok()
                            .filter(|node| !node.account.is_empty())
                            .map(|node| node.account.clone())
                    })
                    .ok()
                    .flatten()
            })
        })
        .ok_or_else(|| "spawn child account is missing".to_string())?;
    let selection: crate::hosted::account::AccountRef = target_account.parse()?;
    let target_provider = selection
        .vertical()
        .capability()
        .native_provider()
        .ok_or_else(|| "spawn child account is not a supported native OAuth account".to_string())?;
    let target_model = tuple_id
        .ok_or_else(|| "spawn child model is missing".to_string())?
        .to_owned();
    let (target_effort, effort_explicit) = if let Some(value) = effort {
        let (effort, explicit) = crate::hosted::runtime::effort_from_config(Some(value));
        if !explicit {
            return Err("spawn child effort is invalid".into());
        }
        (effort, explicit)
    } else {
        crate::hosted::runtime::effort_from_config(None)
    };
    let roster_composition = spawn_roster_composition(&tree_id, agent_id);
    let child_composition =
        spawn_child_composition(parent_composition, target_provider, roster_composition)?;

    let subscriptions = state_roots
        .native_subscriptions_for(&selection)
        .map_err(|failure| failure.message().to_owned())?
        .without_model_lookup_retries();
    // One admission rule with the catalog and inference paths: refresh first
    // (a durable xAI Unknown is reclaimed on the stored refresh token), then
    // read the fail-closed status, then admit.
    subscriptions
        .admit_for_dispatch(target_provider)
        .await
        .map_err(|error| {
            if selection.is_named() {
                return child_provider_failure(error, &selection);
            }
            match error {
                NativeSubscriptionError::CredentialUnavailable => {
                    "target OAuth account is not Ready".to_string()
                }
                _ => format!("target OAuth account status could not be read: {error}"),
            }
        })?;
    // Enrollment chooses only a presentation candidate. Resolution's one
    // authenticated catalog read must affirm its tool mode and named tier.
    let native_tool_mode = target_provider.enrolled_tool_mode(&target_model);
    let processing_tier = spawn_roster_processing_tier(&tree_id, agent_id);
    let model_id = ModelId::new(target_model.clone())
        .map_err(|_| "spawn child model identity is invalid".to_string())?;
    let selected = selected_coding_provider_configuration_with_processing_tier(
        target_provider,
        model_id,
        effort_explicit.then_some(target_effort),
        native_tool_mode,
        child_composition,
        processing_tier,
    )?;
    let limits = product_subscription_request_limits()
        .map_err(|_| "spawn child subscription gate is invalid".to_string())?;
    let resolved = Arc::new(
        subscriptions
            .resolve_spawned_child_provider(
                selected,
                limits,
                startup_deadline.map_or_else(
                    || std::time::Instant::now() + SPAWN_MATERIALIZE_TIMEOUT,
                    tokio::time::Instant::into_std,
                ),
            )
            .await
            .map_err(|error| match error.kind() {
                kind @ NativeSubscriptionError::ProcessingTierNotAdvertised(_) => {
                    crate::hosted::CliFailure::classified(
                        crate::hosted::error::CliFailureKind::Usage,
                        format!(
                            "cannot bind child model `{target_model}` on `{selection}`: {kind}; run `plakd models {selection}` to see offered tiers"
                        ),
                    )
                }
                kind => crate::hosted::CliFailure::new(child_provider_failure(kind, &selection)),
            })?,
    );
    if resolved.native_tool_mode() != native_tool_mode {
        let row_mode = child_tool_mode_label(resolved.native_tool_mode());
        let enrolled_mode = child_tool_mode_label(native_tool_mode);
        return Err(crate::hosted::CliFailure::new(format!(
            "model {target_model}: authenticated row tool mode {row_mode} differs from its enrolled presentation {enrolled_mode}; choose another model",
        )));
    }

    Ok(ProductAgentSpec {
        root_profile: None,
        // The tree host wakes every child on its tracked work (spec 03 §5.2).
        prompt_host_facts: plakous_host_protocol::PromptHostFacts { host_wakes: true },
        product_home: inputs.product_home.map(Path::to_path_buf),
        tool_selection: frozen_child_tool_selection(&tree_id, agent_id)?,
        provider: target_provider,
        account: selection,
        resolved,
        effort: effort_explicit.then_some(target_effort),
        effort_explicit,
        workspace_root,
        cwd: child_path,
        plan_state_authority: child_plan_state_authority(&tree_id, agent_id)?,
        composition: child_composition,
        topology_tree_id: Some(tree_id),
        topology_caller_id: Some(agent_id.to_owned()),
        state_roots,
        scheduled_compaction: inputs.scheduled_compaction,
        max_model_rounds: inputs.max_model_rounds,
        topology_enabled: inputs.topology_enabled,
        continue_after_loss: false,
    })
}

fn child_tool_mode_label(mode: Option<plakous::subscriptions::NativeToolMode>) -> &'static str {
    use plakous::subscriptions::NativeToolMode;
    match mode {
        Some(NativeToolMode::Direct) => "direct",
        Some(NativeToolMode::CodeMode) => "code-mode",
        Some(NativeToolMode::CodeModeOnly) => "code-mode-only",
        None => "none",
    }
}

/// Child `WorkspacePolicy` root is that POSIX copy only.
/// Inherit on the caller copy keeps the parent root; a minted/existing distinct
/// copy is fenced to `child_path` so `../` cannot reach parent or siblings.
/// A probe that cannot answer fails the spawn.
pub(in crate::hosted::agent) fn child_session_workspace_root(
    parent_root: &Path,
    child_path: &Path,
    probe: &dyn plakous::tools::WorkspaceProbe,
) -> crate::hosted::CliResult<PathBuf> {
    if parent_root == child_path {
        return Ok(parent_root.to_path_buf());
    }
    let unavailable = crate::hosted::process_environment::probe_unavailable;
    Ok(
        match (
            probe.canonicalize(parent_root).map_err(unavailable)?,
            probe.canonicalize(child_path).map_err(unavailable)?,
        ) {
            (Some(parent), Some(child)) if parent == child => parent_root.to_path_buf(),
            _ => child_path.to_path_buf(),
        },
    )
}

/// The child's first prompt: the spawn brief alone, or the brief plus a mail
/// body when the first Start comes from `send_agent_message` to a child whose
/// turn never bound.
/// `pub(crate)` so rendered prompt goldens can emit the child's first Start
/// user turn. Production behaviour is unchanged.
pub(crate) fn assignment_start_prompt(
    start_kind: ChildAssignmentStartKind,
    template: &str,
    tier: crate::orchestration::protocol::Tier,
    description: &str,
    prompt: &str,
    schema: &str,
    turn_token: u64,
    message: Option<&str>,
    workspace_path: Option<&str>,
) -> String {
    crate::hosted::child_prompts::ChildAssignmentStart {
        kind: start_kind,
        template,
        tier: prompt_agent_tier(tier),
        description,
        prompt,
        schema,
        turn_token,
        workspace_path,
        message,
    }
    .render()
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "projection boundaries consume owned event facts rather than retaining borrowed inputs across settlement"
)]
fn child_provider_failure(
    error: NativeSubscriptionError,
    account: &crate::hosted::account::AccountRef,
) -> String {
    let detail = format!("spawn child provider could not be resolved: {error}");
    if account.is_named() {
        format!("{account}: {detail}")
    } else {
        detail
    }
}

#[cfg(test)]
mod lookup_failure_tests {
    #[test]
    fn child_binding_has_no_independent_catalog_probe() {
        let Some((_, binding)) =
            include_str!("bind.rs").split_once("pub async fn spawned_child_spec(")
        else {
            panic!("native child binder missing");
        };
        let Some((binding, _)) = binding.split_once("pub(crate) fn assignment_start_prompt") else {
            panic!("native child binder boundary missing");
        };
        assert!(!binding.contains(".model_catalog("));
        assert!(binding.contains(".resolve_spawned_child_provider("));
        assert!(binding.contains("startup_deadline"));
    }

    #[test]
    fn child_resolution_keeps_lookup_attempt_count_and_cause() {
        let message = super::child_provider_failure(
            super::NativeSubscriptionError::ModelLookup {
                attempts: 2,
                cause: "operation deadline",
                retry_after: None,
            },
            &"codex".parse().unwrap(),
        );
        assert!(
            message.contains("model lookup failed after 2 attempts: operation deadline"),
            "{message}"
        );
    }

    #[test]
    fn child_binding_keeps_every_redaction_safe_cause() {
        for error in [
            super::NativeSubscriptionError::Authentication,
            super::NativeSubscriptionError::ModelUnavailable,
            super::NativeSubscriptionError::CatalogDocumentRejected,
            super::NativeSubscriptionError::Transport(None),
        ] {
            assert!(
                super::child_provider_failure(error.clone(), &"codex".parse().unwrap())
                    .ends_with(&error.to_string())
            );
        }
    }

    #[test]
    fn named_child_refusal_names_its_exact_reference_without_a_default_remedy() {
        let message = super::child_provider_failure(
            super::NativeSubscriptionError::CredentialUnavailable,
            &"claude/work".parse().unwrap(),
        );
        assert!(message.contains("claude/work"));
        assert!(!message.contains("plakd login claude"));
    }
}
