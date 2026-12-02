//! The product's one child controller over the hosted child services.

use std::pin::Pin;

use super::{ProductChildSessionBinder, ProductLiveCanceller, ProductMailDeliverer};

/// The product's child controller: each child service's hosted
/// implementation behind the one port the tree's tools hold.
pub(in crate::hosted::agent) struct ProductChildController {
    pub(in crate::hosted::agent) binder: ProductChildSessionBinder,
    pub(in crate::hosted::agent) deliverer: ProductMailDeliverer,
    pub(in crate::hosted::agent) canceller: ProductLiveCanceller,
    /// A root runtime built against the hub without a session attachment
    /// keeps the tree resident while its tools live.
    pub(in crate::hosted::agent) _residency: Option<crate::hosted::topology_runtime::HubResidency>,
}

type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl crate::hosted::agent_tree_tools::ChildController for ProductChildController {
    fn services(&self) -> crate::hosted::agent_tree_tools::ChildServices {
        crate::hosted::agent_tree_tools::ChildServices::ALL
    }

    fn settle_spawn_refusal_for_close<'a>(
        &'a self,
        agent_id: &'a str,
        attempt_id: &'a crate::orchestration::protocol::AttemptId,
    ) -> Boxed<'a, Result<(), crate::hosted::agent_tree::TopologyError>> {
        Box::pin(async move {
            let port = super::super::recovery::ParentSessionPort {
                parent: self.binder.parent.clone(),
            };
            super::super::recovery::settle_uncreated_for_close(
                &self.deliverer.runtime,
                &port,
                agent_id,
                attempt_id,
            )
            .await
        })
    }

    fn paired_runner_names(&self) -> Vec<String> {
        self.binder
            .parent
            .state_roots()
            .runner_registry()
            .map_or_else(Vec::new, |registry| {
                let mut names = registry
                    .rows()
                    .into_iter()
                    .filter(|row| row.runner.runner_id != "local")
                    .flat_map(|row| row.runner.names)
                    .collect::<Vec<_>>();
                names.sort_unstable();
                names
            })
    }

    fn runner_name(&self, id: &str) -> String {
        self.binder
            .parent
            .state_roots()
            .runner_registry()
            .and_then(|registry| {
                registry
                    .rows()
                    .into_iter()
                    .find(|row| row.runner.runner_id == id)
            })
            .and_then(|row| row.runner.names.into_iter().next())
            .unwrap_or_else(|| id.to_owned())
    }

    fn resolve_runner(
        &self,
        name: &str,
    ) -> Result<String, crate::hosted::agent_tree::TopologyError> {
        self.binder.parent.state_roots().resolve_spawn_runner(name)
    }

    fn require_runner_ready<'a>(
        &'a self,
        id: &'a str,
    ) -> Boxed<'a, Result<(), crate::hosted::agent_tree::TopologyError>> {
        Box::pin(
            self.binder
                .parent
                .state_roots()
                .require_spawn_runner_ready(id),
        )
    }

    fn admit_spawn(
        &self,
        caller_id: &str,
        request: &crate::orchestration::protocol::SpawnAgentRequest,
    ) -> Result<(), crate::hosted::agent_tree::TopologyError> {
        self.binder.admit_spawn(caller_id, request)
    }

    fn spawn_parent_composition(
        &self,
        _caller_id: &str,
    ) -> Option<plakous_host_protocol::CompositionSelection> {
        // One controller serves one caller's tools, and its parent is that
        // caller, so the composition it runs is the parent's.
        Some(self.binder.parent.child_inputs().composition.into())
    }

    fn admit_binding<'a>(
        &'a self,
        template: &'a crate::orchestration::protocol::TemplateName,
        binding: &'a crate::hosted::orchestration::RosterBinding,
    ) -> Boxed<'a, Result<(), crate::hosted::agent_tree::TopologyError>> {
        self.binder.admit_binding(template, binding)
    }

    fn resolve_account<'a>(
        &'a self,
        card_account: &'a str,
    ) -> Boxed<'a, Result<Option<String>, crate::hosted::agent_tree::TopologyError>> {
        Box::pin(async move {
            super::bind::spawn_account(&self.binder.parent, card_account)
                .await
                .map(|account| (account != card_account).then_some(account))
                .map_err(|message| {
                    crate::hosted::agent_tree::TopologyError::new(
                        crate::orchestration::protocol::TopologyErrorCode::ModelNotAdmitted,
                        format!("{message}; no agent was spawned"),
                    )
                })
        })
    }

    fn bind(
        &self,
        start: crate::hosted::agent_tree_tools::SpawnStart,
    ) -> Boxed<
        '_,
        Result<
            crate::hosted::agent_tree_tools::SpawnBound,
            crate::hosted::agent_tree_tools::SpawnBindError,
        >,
    > {
        self.binder.bind(start)
    }

    fn deliver(
        &self,
        request: crate::hosted::agent_tree_tools::MailDeliveryRequest,
    ) -> Boxed<
        '_,
        Result<
            crate::hosted::agent_tree_tools::MailDeliveryAck,
            crate::hosted::agent_tree_tools::MailDeliveryFailure,
        >,
    > {
        self.deliverer.deliver(request)
    }

    fn withdraw_followup(
        &self,
        driver: crate::hosted::agent_tree_tools::TreeDriver,
        agent_id: String,
        message_id: String,
        receipt: Option<(String, crate::orchestration::protocol::TopologyErrorCode)>,
    ) -> Boxed<'_, Result<(), crate::hosted::agent_tree::TopologyError>> {
        self.deliverer
            .withdraw_followup(driver, agent_id, message_id, receipt)
    }

    fn cancel_agents(
        &self,
        agent_ids: Vec<String>,
        signalled: tokio::sync::oneshot::Sender<()>,
    ) -> Boxed<
        '_,
        Result<
            crate::hosted::agent_tree_tools::LiveCancelOutcome,
            crate::hosted::agent_tree_tools::LiveCancelFailure,
        >,
    > {
        self.canceller.cancel_agents(agent_ids, signalled)
    }

    fn prepare_followup(
        &self,
        caller_id: String,
        agent_id: String,
        acknowledged: bool,
    ) -> Boxed<
        '_,
        Result<
            Option<crate::hosted::agent_tree_tools::FollowupRecompile>,
            crate::hosted::agent_tree::TopologyError,
        >,
    > {
        self.deliverer
            .prepare_followup(caller_id, agent_id, acknowledged)
    }

    fn recover_followup(
        &self,
        agent_id: String,
        expected_attempt_id: crate::orchestration::protocol::AttemptId,
    ) -> Boxed<'_, Result<(), crate::hosted::agent_tree::TopologyError>> {
        Box::pin(async move {
            let port = crate::hosted::agent::recovery::ParentSessionPort {
                parent: self.binder.parent.clone(),
            };
            crate::hosted::agent::recovery::recover_child(
                &self.deliverer.runtime,
                &port,
                &agent_id,
                Some(&expected_attempt_id),
            )
            .await?;
            match self
                .deliverer
                .runtime
                .read(|tree| tree.recovery_need(&agent_id))??
            {
                crate::hosted::agent_tree::RecoveryNeed::Workspace { code, reason } => {
                    Err(crate::hosted::agent_tree::TopologyError::new(code, reason))
                }
                _ => Ok(()),
            }
        })
    }
}
