//! The product side of `plakd host`'s session directory (spec 02 §4.4,
//! §4.6): the rows its stores show, the newest session of a tree, a
//! session's open in its own workspace, and an open's refusal.
//!
//! A row's `hosted_elsewhere` comes from its tree's custody after the
//! sealed liveness check (`holder_elsewhere`): a crashed host's or client's
//! stale custody never reads as held, and a holder on another machine,
//! which cannot be proven gone, always does.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
};

use plakous_host_protocol::wire::{
    HostedElsewhere, NodeAddress, RequestRefusal, SessionActivity, SessionEnvironment, SessionRow,
};
use plakous_hosted::error::{CliFailure, CliResult};
use plakous_hosted::host_service::AttachmentCount;
use plakous_hosted::host_service::wire::{Created, HostSessions, OpenedSession, session_root_of};
use plakous_hosted::runtime::{
    IDLE_RELEASE, IdleRelease, RootStanding, SharedSessionWorkers, spawn_keyed_host_worker,
};
use plakous_recursive_subagents::tree::{
    ContinuationCause, CustodyHost, LossContinuationState, ProductAgentTree, holder_elsewhere,
};
use plakous_recursive_subagents_store::{SqliteTreeStore, TreeInspection};

use crate::shell::services::Services;
use crate::store::ProductStore;
use crate::surface_protocol::PlakExtension;

mod archived;
mod directory;
mod directory_work_v13;
pub(crate) mod history;
mod lifecycle;
mod options;
#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "durable dormant-stop fixtures")]
mod pending_stop_tests;
mod placement;
pub(super) mod runner_views;
use placement::Placement;

/// This home's sessions, as `plakd host` serves them.
pub(super) struct ProductSessions {
    console: Arc<super::console::Console>,
    runtime: Option<tokio::runtime::Handle>,
    workers: Option<SharedSessionWorkers>,
    services: Services,
    idle_release: Option<std::time::Duration>,
    product: Mutex<Option<ProductStore>>,
    tree: Arc<SqliteTreeStore>,
    directory: directory::Directory,
    placement: Box<dyn Placement>,
    idle_reason: Mutex<Option<&'static str>>,
    startup: Arc<super::startup::Startup>,
}

impl ProductSessions {
    /// The sessions of `services`' home.
    ///
    /// # Errors
    ///
    /// The tree store does not open.
    pub(super) fn new(
        services: &Services,
        idle_release: Option<std::time::Duration>,
        runtime: Option<tokio::runtime::Handle>,
    ) -> CliResult<Self> {
        let switches = crate::product_config::ProductConfig::console_switches(services.paths()?)
            .unwrap_or_else(|_| {
                eprintln!(
                    "plakd host: unreadable console configuration; web console reads disabled"
                );
                plakd_wire_types::console::ConfiguredSwitches {
                    web_accounts_read: false,
                    web_config_read: false,
                    web_credentials_write: false,
                    web_config_write: false,
                    web_files_read: false,
                    web_terminal: false,
                }
            });
        Self::with_switches(services, idle_release, runtime, switches)
    }

    pub(super) fn with_switches(
        services: &Services,
        idle_release: Option<std::time::Duration>,
        runtime: Option<tokio::runtime::Handle>,
        switches: plakd_wire_types::console::ConfiguredSwitches,
    ) -> CliResult<Self> {
        let tree = Arc::new(
            crate::store::tree::open_tree_store(services.paths()?).map_err(CliFailure::new)?,
        );
        Ok(Self {
            console: super::console::Console::with_clock(
                services.paths()?.clone(),
                services.home().state()?.to_path_buf(),
                services.custody()?,
                runtime.clone(),
                switches,
                services.clock(),
            ),
            runtime: runtime.clone(),
            workers: runtime.clone().map(SharedSessionWorkers::new),
            placement: Box::new(placement::RegistryPlacement {
                services: services.clone(),
                runtime: runtime.clone(),
            }),
            services: services.clone(),
            idle_release,
            product: Mutex::new(None),
            directory: directory::Directory::start(services.paths()?, Arc::clone(&tree))?,
            tree,
            idle_reason: Mutex::new(None),
            startup: Arc::new(super::startup::Startup::ready()),
        })
    }

    /// Gates opens, creation and runner-dependent lifecycle changes on
    /// `startup` (spec 02 §4.6).
    pub(super) fn with_startup(mut self, startup: Arc<super::startup::Startup>) -> Self {
        self.startup = startup;
        self
    }

    pub(super) fn close_workers(&self) {
        if let Some(workers) = &self.workers {
            workers.close();
        }
    }

    /// Waits for the startup inventories before work that depends on them.
    fn admit(&self, runner_id: &str) -> CliResult<()> {
        if self.startup.is_ready() {
            return Ok(());
        }
        self.startup.admit(
            &runner_views::label(runner_id, &self.services.runners().rows()),
            super::startup::ADMISSION_WAIT,
        )
    }

    fn admit_session(&self, session: &str) -> Result<(), RequestRefusal> {
        if self.startup.is_ready() {
            return Ok(());
        }
        let runner = self.saved_runner(session)?;
        self.admit(&runner)
            .map_err(|failure| self.refusal(session, &failure))
    }

    /// The saved runner of `session` from its product row alone.
    fn saved_runner(&self, session: &str) -> Result<String, RequestRefusal> {
        let paths =
            self.services
                .paths()
                .map_err(|failure| RequestRefusal::SessionUnavailable {
                    detail: failure.message().to_owned(),
                })?;
        let record =
            ProductStore::inspect_session_metadata_read_only(paths, session).map_err(|error| {
                RequestRefusal::SessionUnavailable {
                    detail: error.to_string(),
                }
            })?;
        Ok(record
            .runner
            .map_or_else(|| "local".to_owned(), |runner| runner.runner_id))
    }

    pub(super) fn serve_directory(&mut self, runtime: &tokio::runtime::Handle) -> CliResult<()> {
        self.directory.serve(
            self.services.paths()?,
            runtime,
            self.services.runners().changes(),
        )
    }

    fn stop_roots(
        &self,
        record: &crate::store::sessions::SessionRecord,
    ) -> CliResult<plakous_hosted::agent::ProductStateRoots> {
        let context = if record.runner.is_some() {
            self.services
                .paths()?
                .for_remote_workspace(&record.workspace_root)
        } else {
            self.services.paths()?.for_workspace(&record.workspace_root)
        };
        Ok(self.services.state_roots_for(&context)?.for_runner_stop(
            self.services.runners().clone(),
            record
                .runner
                .as_ref()
                .map_or("local", |runner| runner.runner_id.as_str()),
        ))
    }

    fn with_product<T>(
        &self,
        read: impl FnOnce(&mut ProductStore) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut product = self.product.lock().unwrap_or_else(PoisonError::into_inner);
        if product.is_none() {
            let paths = self
                .services
                .paths()
                .map_err(|failure| failure.message().to_owned())?;
            *product = Some(ProductStore::open(paths).map_err(|error| error.to_string())?);
        }
        let store = product
            .as_mut()
            .ok_or_else(|| "the product store is unavailable".to_owned())?;
        read(store)
    }

    /// The live process other than this one that holds the session of
    /// `tree_id` and `locator`: its tree's custody holder, else its runtime
    /// lease's holder, each unless proven gone.
    ///
    /// # Errors
    ///
    /// The tree store cannot be read: a holder is never read free on an
    /// error.
    fn elsewhere(
        &self,
        tree_id: &str,
        locator: Option<plakous::sessions::SessionLocator>,
    ) -> Result<Option<HostedElsewhere>, String> {
        let paths = self
            .services
            .paths()
            .map_err(|failure| failure.message().to_owned())?;
        holder(paths, &self.tree, tree_id, locator).map(|holder| holder.as_ref().map(Holder::wire))
    }
}

fn holder(
    paths: &crate::home::paths::PlakPaths,
    tree: &SqliteTreeStore,
    tree_id: &str,
    locator: Option<plakous::sessions::SessionLocator>,
) -> Result<Option<Holder>, String> {
    let custody = holder_elsewhere(tree, tree_id)
        .map_err(|error| format!("the tree store could not be read: {error}"))?;
    if let Some(holder) = custody {
        return Ok(Some(Holder::Tree(holder)));
    }
    Ok(locator.and_then(|locator| {
        crate::store::holders::runtime_holder(paths, locator)
            .map(|holder| Holder::Runtime(locator, holder))
    }))
}

enum Holder {
    Tree(CustodyHost),
    Runtime(
        plakous::sessions::SessionLocator,
        crate::store::holders::BranchHolder,
    ),
}

impl Holder {
    fn wire(&self) -> HostedElsewhere {
        match self {
            Self::Tree(holder) => HostedElsewhere {
                host_name: holder.host_name.clone(),
                binary: holder.binary.clone(),
                pid: holder.instance.pid(),
            },
            Self::Runtime(_, holder) => HostedElsewhere {
                host_name: holder.host_name.clone(),
                binary: None,
                pid: holder.pid,
            },
        }
    }

    fn gone(&self, paths: &crate::home::paths::PlakPaths, tree: &SqliteTreeStore) -> bool {
        use plakous_recursive_subagents::tree::TreeCustody as _;
        match self {
            Self::Tree(holder) => tree.liveness_dir().is_some_and(|dir| {
                plakous_recursive_subagents::tree::custody_holder_gone(&dir, holder)
            }),
            Self::Runtime(locator, holder) => {
                crate::store::holders::runtime_holder(paths, *locator).as_ref() != Some(holder)
            }
        }
    }
}

/// Whether the start scan opens a session whose root stands so: a planned
/// handoff's continuation runs by itself, a decided continuation a crash
/// left pending is resubmitted at the open, and a held loss continues by
/// itself unless `resume_after_loss = "hold"`.
const fn owes_open(standing: RootStanding, continue_losses: bool) -> bool {
    match standing {
        RootStanding::Continuing { handoff: true, .. }
        | RootStanding::Continuing { held: false, .. } => true,
        RootStanding::Continuing { held: true, .. } => continue_losses,
        RootStanding::Clear | RootStanding::Stopped | RootStanding::ContinuationNeedsResume => {
            false
        }
    }
}

/// Read the same bounded continuation authority the parent-tree open consumes;
/// inspecting it never takes custody or admits a child turn.
fn child_handoff_owed(paths: &crate::home::paths::PlakPaths, tree_id: &str) -> CliResult<bool> {
    let observed = SqliteTreeStore::inspect(&paths.subagents_database(), tree_id)
        .map_err(|error| CliFailure::new(error.message()))?;
    let TreeInspection::Tree(persisted) = observed else {
        return Ok(false);
    };
    Ok(ProductAgentTree::reopen(*persisted)
        .loss_continuations()
        .into_iter()
        .any(|(_, continuation)| {
            continuation.cause == ContinuationCause::Handoff
                && continuation.state != LossContinuationState::Running
        }))
}

impl ProductSessions {
    /// The sessions the host-start scan opens (spec 02 §4.6), among the
    /// uncapped recovery candidates, newest first.
    ///
    /// # Errors
    ///
    /// The stores cannot be read.
    pub(super) fn owed(&self) -> CliResult<Vec<String>> {
        let continue_losses =
            crate::product_config::ProductConfig::load_user(self.services.paths()?)
                .map_err(CliFailure::new)?
                .resume_after_loss
                != Some(crate::product_config::ResumeAfterLoss::Hold);
        let store = self.services.session_records()?;
        let mut entries = self
            .with_product(|product| product.continuation_candidates())
            .map_err(CliFailure::new)?;
        let paths = self.services.paths()?;
        for tree_id in self
            .tree
            .handoff_candidate_tree_ids()
            .map_err(|error| CliFailure::new(error.detail))?
        {
            if let Some(session) = self
                .with_product(|product| product.head_of_tree(&tree_id))
                .map_err(CliFailure::new)?
            {
                entries.push(session);
            }
        }
        entries.sort();
        entries.dedup();
        let mut owed = Vec::new();
        for id in entries {
            let Ok(record) = store.load(&id) else {
                continue;
            };
            if !record.archived
                && (plakous_hosted::runtime::root_standing(store.as_ref(), &id)
                    .is_ok_and(|standing| owes_open(standing, continue_losses))
                    || (self
                        .with_product(|product| product.head_of_tree(&record.node.tree_id))
                        .map_err(CliFailure::new)?
                        .as_deref()
                        == Some(id.as_str())
                        && child_handoff_owed(paths, &record.node.tree_id)?))
            {
                owed.push(record);
            }
        }
        owed.sort_by(|left, right| {
            right
                .updated_at_unix
                .cmp(&left.updated_at_unix)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(owed.into_iter().map(|record| record.id).collect())
    }
}

/// Re-read durable eligibility before retrying a startup continuation. A
/// stopped, archived or deleted session must not be reopened by stale debt.
pub(super) fn continuation_owed(services: &Services, id: &str) -> CliResult<bool> {
    let paths = services.paths()?;
    let mut product =
        ProductStore::open(paths).map_err(|error| CliFailure::new(error.to_string()))?;
    if !product.session_exists(id).map_err(CliFailure::new)? {
        return Ok(false);
    }
    let record = product.load(id).map_err(CliFailure::new)?;
    if record.archived {
        return Ok(false);
    }
    let continue_losses = crate::product_config::ProductConfig::load(paths)
        .map_err(CliFailure::new)?
        .resume_after_loss
        != Some(crate::product_config::ResumeAfterLoss::Hold);
    let store = services.session_records()?;
    let standing = plakous_hosted::runtime::root_standing(store.as_ref(), id)?;
    Ok(owes_open(standing, continue_losses)
        || (product
            .head_of_tree(&record.node.tree_id)
            .map_err(CliFailure::new)?
            .as_deref()
            == Some(id)
            && child_handoff_owed(paths, &record.node.tree_id)?))
}

/// What a dormant row's activity is by its root's durable intents.
const fn activity_of(standing: RootStanding) -> SessionActivity {
    match standing {
        RootStanding::Stopped => SessionActivity::Stopped,
        RootStanding::ContinuationNeedsResume
        | RootStanding::Continuing {
            handoff: false,
            held: true,
        } => SessionActivity::HeldAfterLoss,
        RootStanding::Continuing { .. } => SessionActivity::Continuing,
        RootStanding::Clear => SessionActivity::Idle,
    }
}

/// A session another process holds runs its tools there; any other is, or
/// would be, served by this host, with its environment.
const fn environment_of(held_elsewhere: bool) -> SessionEnvironment {
    if held_elsewhere {
        SessionEnvironment::Cli
    } else {
        SessionEnvironment::Host
    }
}

impl HostSessions<PlakExtension> for ProductSessions {
    fn wire_version(&self) -> u32 {
        plakd_wire_types::v13::WIRE_VERSION
    }

    fn observation_filter(
        &self,
    ) -> Option<plakous_hosted::host_service::wire::ObservationFilter<PlakExtension>> {
        Some(super::protocol_13::observes)
    }

    fn directory_projection(
        self: Arc<Self>,
    ) -> Option<Box<dyn plakous_hosted::host_service::wire::DirectoryProjection<PlakExtension>>>
    {
        Some(Box::new(DirectoryProjection {
            product: self,
            sent: BTreeMap::new(),
        }))
    }

    fn decode_frame(
        &self,
        line: &str,
    ) -> Result<
        plakous_hosted::host_service::wire::ClientInput<PlakExtension>,
        plakous_host_protocol::wire::WireError,
    > {
        super::protocol_13::decode(line)
    }

    fn encode_frame(
        &self,
        host: &plakous_hosted::host_service::wire::SessionHost<PlakExtension>,
        frame: &plakous_host_protocol::wire::HostFrame<PlakExtension>,
    ) -> Result<Option<String>, plakous_host_protocol::wire::WireError> {
        super::protocol_13::encode(frame.clone(), |rows| {
            self.directory
                .project_served(&rows, &self.services.runners().rows(), host)
        })
    }

    fn encode_transcript_scope_expired(
        &self,
        id: plakous_host_protocol::wire::RequestId,
    ) -> Result<Option<String>, plakous_host_protocol::wire::WireError> {
        super::protocol_13::encode_transcript_scope_expired(id).map(Some)
    }

    fn prepare_viewport(
        &self,
        session: &str,
        generation: u64,
        root: Option<&plakous_hosted::runtime::RootTranscript>,
        retained: Option<&plakous_hosted::host_service::wire::ViewportRevision>,
    ) -> Result<Option<Box<dyn plakous_hosted::host_service::wire::PreparedViewport>>, RequestRefusal>
    {
        let paths =
            self.services
                .paths()
                .map_err(|failure| RequestRefusal::SessionUnavailable {
                    detail: failure.message().to_owned(),
                })?;
        super::protocol_13::prepare(paths, session, generation, root, retained).map(Some)
    }

    fn state_key(&self) -> String {
        crate::home::state::state_key()
    }
    fn host_request_timeout(
        &self,
        request: &plakd_wire_types::console::HostRequest,
    ) -> Result<plakd_wire_types::console::HostResponse, RequestRefusal> {
        if super::console::is_write(request) {
            Ok(plakd_wire_types::console::HostResponse::OperationOutcomeUnknown {})
        } else {
            Err(RequestRefusal::DeadlineExceeded)
        }
    }
    fn host_request_refused(
        &self,
        context: plakous_hosted::host_service::wire::HostRequestContext,
        reason: &RequestRefusal,
    ) {
        self.console.audit(
            &context,
            "console_admission",
            None,
            if matches!(reason, RequestRefusal::RateLimited { .. }) {
                "rate_limited"
            } else {
                "refusal"
            },
            None,
        );
    }
    fn host_disconnect(
        &self,
        principal: &plakous_hosted::host_service::wire::HostPrincipal,
        connection: u64,
        generation: u64,
    ) {
        self.console.disconnect(principal, connection, generation);
        if let Some(terminals) = self.services.terminal_registry() {
            terminals.disconnect(principal, connection, generation);
        }
    }
    fn operator_terminals_blocked(&self, session: Option<&str>) -> bool {
        self.services.terminal_registry().is_some_and(|registry| {
            session.map_or_else(
                || registry.blocks_idle_exit(),
                |session| registry.resident_reason(session).is_some(),
            )
        })
    }
    fn host_read_limits(&self) -> plakous_hosted::host_service::wire::HostReadLimits {
        super::host_read_limits()
    }
    fn welcome_extension(
        &self,
        principal: &plakous_hosted::host_service::wire::HostPrincipal,
        limits: &plakous_hosted::host_service::wire::HostReadLimits,
    ) -> <PlakExtension as plakous_host_protocol::ProtocolExtension>::WelcomeExtension {
        Some(self.console.welcome(principal, limits))
    }
    fn host_request(
        &self,
        context: plakous_hosted::host_service::wire::HostRequestContext,
        request: plakd_wire_types::console::HostRequest,
    ) -> plakous_hosted::host_service::wire::HostReadTask<PlakExtension> {
        if super::console::terminals::is_request(&request) {
            return self.console.terminal_request(
                context,
                request,
                self.services.terminal_registry().cloned(),
            );
        }
        if super::console::files::target(&request).is_some() {
            return self.console.workspace_request(
                context,
                request,
                self.services.clone(),
                Arc::clone(&self.tree),
            );
        }
        self.console.request(context, request)
    }
    fn host_stream(
        &self,
        context: &plakous_hosted::host_service::wire::HostRequestContext,
    ) -> Option<plakous_host_protocol::wire::HostFrame<PlakExtension>> {
        self.console.terminal_output(context)
    }
    fn host_response_sent(
        &self,
        context: &plakous_hosted::host_service::wire::HostRequestContext,
        response: &plakd_wire_types::console::HostResponse,
    ) {
        self.console.terminal_response_sent(context, response);
    }
    fn host_stream_notify(
        &self,
        context: &plakous_hosted::host_service::wire::HostRequestContext,
    ) -> Option<Arc<tokio::sync::Notify>> {
        self.console.terminal_notify(context)
    }
    fn contains(&self, session: &str) -> Result<bool, String> {
        self.with_product(|store| store.session_exists(session))
    }
    fn stored_view(
        &self,
        session: &str,
        include_unarchived: bool,
        presentation: bool,
    ) -> Result<
        Option<plakous_hosted::host_service::wire::StoredSessionView<PlakExtension>>,
        RequestRefusal,
    > {
        self.read_stored(session, include_unarchived, presentation)
    }

    fn deferred_open(&self, session: &str) -> Option<CliFailure> {
        if self.startup.is_ready() {
            return None;
        }
        let runner = self.saved_runner(session).ok()?;
        self.startup.deferred(&runner_views::label(
            &runner,
            &self.services.runners().rows(),
        ))
    }

    fn runner_label(&self, id: &str) -> plakous_host_protocol::wire::RunnerLabel {
        runner_views::label(id, &self.services.runners().rows())
    }

    fn options(
        &self,
        workspace: Option<&plakous_host_protocol::wire::WorkspaceProbe>,
        progress: &mut dyn FnMut(
            plakous_hosted::host_service::wire::PickerProgress,
        ) -> Result<(), String>,
    ) -> Result<plakous_host_protocol::wire::SessionOptions, RequestRefusal> {
        // Picker probes need the runner registry the startup prepares.
        self.admit("local").map_err(|failure| {
            failure
                .wire_refusal()
                .cloned()
                .unwrap_or(RequestRefusal::Backpressure)
        })?;
        self.session_options(workspace, progress)
    }

    fn rename(&self, session: &str, title: Option<&str>) -> Result<Option<String>, RequestRefusal> {
        crate::commands::session::lifecycle::rename_session(&self.services, session, title)
            .map_err(|error| lifecycle::refusal(session, error))
    }

    fn archive(&self, session: &str, archived: bool) -> Result<(), RequestRefusal> {
        self.admit_session(session)?;
        crate::commands::session::lifecycle::set_archived(&self.services, session, archived)
            .map_err(|error| lifecycle::refusal(session, error))
    }

    fn delete(
        &self,
        session: &str,
        abandon_children: bool,
        abandon_jobs: bool,
    ) -> Result<(), RequestRefusal> {
        self.admit_session(session)?;
        crate::commands::session::lifecycle::delete_confirmed(
            &self.services,
            session,
            abandon_children,
            abandon_jobs,
        )
        .map_err(|error| lifecycle::refusal(session, error))
    }

    fn rows(
        &self,
        workspace: Option<&str>,
        runner: Option<&str>,
        include_archived: bool,
    ) -> Result<Vec<SessionRow>, String> {
        self.directory.rows(
            workspace,
            runner,
            include_archived,
            &self.services.runners().rows(),
        )
    }

    fn directory_changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.directory.changes())
    }

    fn session_of(&self, node: &NodeAddress) -> Result<Option<String>, String> {
        self.with_product(|store| store.head_of_tree(&node.tree_id))
    }

    fn open(&self, session: &str) -> CliResult<OpenedSession<PlakExtension>> {
        let record = self
            .services
            .session_records()?
            .load(session)
            .map_err(CliFailure::new)?;
        let runner_id = record
            .runner
            .as_ref()
            .map_or("local", |runner| runner.runner_id.as_str());
        self.admit(runner_id)?;
        self.placement
            .validate(
                &runner_views::label(runner_id, &self.services.runners().rows()),
                record
                    .workspace_root
                    .to_str()
                    .ok_or_else(|| CliFailure::new("runner workspace is not UTF-8"))?,
            )
            .map_err(|refusal| {
                CliFailure::new("session placement refused before open").with_wire_refusal(refusal)
            })?;
        open_session(
            &self.services,
            session,
            self.idle_release.unwrap_or(IDLE_RELEASE),
            self.workers
                .as_ref()
                .ok_or_else(|| CliFailure::new("the host executor is unavailable"))?,
        )
    }

    fn rebind(&self, session: &str, cause: &str) -> CliResult<Created> {
        let record = self
            .services
            .session_records()?
            .load(session)
            .map_err(CliFailure::new)?;
        self.admit(
            record
                .runner
                .as_ref()
                .map_or("local", |runner| runner.runner_id.as_str()),
        )?;
        let (target, _) =
            crate::carry::rebind::session::rebind_session(&self.services, &record, cause)?;
        Ok(Created {
            node: NodeAddress {
                tree_id: target.node.tree_id,
                agent_id: target.node.agent_id,
            },
            session: target.id,
            environment: SessionEnvironment::Host,
        })
    }

    fn stop_dormant(&self, session: &str) -> CliResult<()> {
        let store = self.services.session_records()?;
        let mut record = store.load(session).map_err(CliFailure::new)?;
        if record.archived {
            return Ok(());
        }
        if let Some(holder) = self
            .elsewhere(&record.node.tree_id, record.plakous_locator)
            .map_err(CliFailure::new)?
        {
            return Err(CliFailure::hosted_elsewhere(format!(
                "another live process holds this session (pid {})",
                holder.pid
            )));
        }
        self.admit(
            record
                .runner
                .as_ref()
                .map_or("local", |runner| runner.runner_id.as_str()),
        )?;
        let roots = self.stop_roots(&record)?;
        let stop =
            plakous_hosted::runtime::stop_dormant_session(&roots, store.as_ref(), &mut record);
        if let Some(runtime) = &self.runtime {
            return runtime.block_on(stop);
        }
        #[cfg(test)]
        {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| CliFailure::new(error.to_string()))?;
            runtime.block_on(stop)
        }
        #[cfg(not(test))]
        Err(CliFailure::new("the host executor is unavailable"))
    }

    fn runner_pending(&self, session: &str) -> bool {
        let roots = (|| -> CliResult<_> {
            let record = self
                .services
                .session_records()?
                .load(session)
                .map_err(CliFailure::new)?;
            if record.archived {
                return Ok(None);
            }
            self.stop_roots(&record)
                .map(|roots| Some((roots, record.node.tree_id)))
        })();
        roots.map_or(true, |roots| {
            roots.is_some_and(|(roots, tree)| roots.tree_runner_stop_pending(&tree))
        })
    }

    fn durable_idle_exit_blocked(&self) -> bool {
        if self
            .services
            .terminal_registry()
            .is_some_and(|registry| registry.blocks_idle_exit())
        {
            return true;
        }
        let reason = match self.with_product(ProductStore::idle_debt) {
            Err(_) => Some("durable state unreadable"),
            Ok((true, _)) => Some("durable continuation"),
            Ok((false, runners)) => runners
                .iter()
                .any(|runner| {
                    self.services.state_roots().map_or(true, |roots| {
                        roots
                            .for_runner_stop(self.services.runners().clone(), runner)
                            .runner_pending()
                    })
                })
                .then_some("recorded runner stop unsettled"),
        };
        let mut previous = self
            .idle_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *previous != reason {
            eprintln!(
                "plakd host: idle eligibility changed: {}",
                reason.unwrap_or("durable debt clear")
            );
            *previous = reason;
        }
        reason.is_some()
    }

    fn refusal(&self, session: &str, failure: &CliFailure) -> RequestRefusal {
        if let Some(refusal) = failure.wire_refusal() {
            return refusal.clone();
        }
        let held = (failure.code() == Some("tree_hosted_elsewhere"))
            .then(|| {
                let record = self.with_product(|store| store.load(session)).ok()?;
                self.elsewhere(&record.node.tree_id, record.plakous_locator)
                    .ok()
                    .flatten()
            })
            .flatten();
        match held {
            Some(holder) => RequestRefusal::TreeHostedElsewhere {
                host_name: holder.host_name,
                binary: holder.binary,
                pid: holder.pid,
            },
            None => RequestRefusal::SessionUnavailable {
                detail: failure.message().to_owned(),
            },
        }
    }

    fn create(
        &self,
        creation: &plakous_hosted::host_service::wire::Creation<'_>,
    ) -> Result<Created, RequestRefusal> {
        if creation.profile.is_some() && (creation.template.is_some() || creation.model.is_some()) {
            return Err(RequestRefusal::Malformed {
                detail: "profile cannot be combined with template or model".to_owned(),
            });
        }
        let workspace = creation.workspace;
        let request_id = creation.request_id;
        let request = uuid::Uuid::parse_str(request_id).map_err(|_| RequestRefusal::Malformed {
            detail: "new_session's request_id is not a uuid".to_owned(),
        })?;
        let session = session_for_request(
            &plakous_recursive_subagents::tree::custody_host().host_id,
            request,
        );
        let created = |session: String| Created {
            node: NodeAddress {
                tree_id: session.clone(),
                agent_id: session.clone(),
            },
            session,
            environment: SessionEnvironment::Host,
        };
        let unavailable = |failure: CliFailure| RequestRefusal::SessionUnavailable {
            detail: failure.message().to_owned(),
        };
        let store = self.services.session_records().map_err(unavailable)?;
        let replayed = |existing: &crate::store::sessions::SessionRecord| {
            if replays(existing, creation) {
                Ok(created(session.clone()))
            } else {
                Err(RequestRefusal::Malformed {
                    detail: "new_session's request_id names a session made with another \
                             workspace or template"
                        .to_owned(),
                })
            }
        };
        // A replay of the same request finds the session it created.
        if let Ok(existing) = store.load(&session) {
            return replayed(&existing);
        }
        self.admit(&creation.runner.runner_id)
            .map_err(|failure| self.refusal(&session, &failure))?;
        let validated = self.placement.validate(creation.runner, workspace)?;
        let local_workspace = validated
            .runner
            .is_none()
            .then(|| validated.workspace.clone());
        let mut record = new_record(&self.services, creation, validated, &session)?;
        let mut commit = || {
            #[cfg(test)]
            crate::store::lifecycle_crash_cut("host_create_before_commit");
            match store.save(&mut record) {
                Ok(()) => {
                    #[cfg(test)]
                    crate::store::lifecycle_crash_cut("host_create_after_commit");
                    Ok(created(session.clone()))
                }
                // A concurrent replay created it first.
                Err(error) => match store.load(&session) {
                    Ok(existing) => replayed(&existing),
                    Err(_) => Err(RequestRefusal::SessionUnavailable {
                        detail: error.to_string(),
                    }),
                },
            }
        };
        if let Some(workspace) = local_workspace {
            self.services
                .runner_overlap()
                .with_local_admission(workspace, commit)
                .map_err(|failure| {
                    runner_views::refusal(creation.runner, failure, &self.services.runners().rows())
                })?
        } else {
            commit()
        }
    }
}

struct DirectoryProjection {
    product: Arc<ProductSessions>,
    sent: BTreeMap<String, plakd_wire_types::v13::SessionRow>,
}

impl plakous_hosted::host_service::wire::DirectoryProjection<PlakExtension>
    for DirectoryProjection
{
    fn update(
        &mut self,
        host: &plakous_hosted::host_service::wire::SessionHost<PlakExtension>,
        attachment: u64,
        seq: u64,
        include_archived: bool,
    ) -> Result<Option<String>, plakous_host_protocol::wire::WireError> {
        // Publishing the first projection is a directory change.
        if !self.product.directory.projected() {
            return Ok(None);
        }
        let rows = self.product.directory.draft_rows(
            None,
            None,
            include_archived,
            &self.product.services.runners().rows(),
            host,
        );
        let next = rows
            .iter()
            .map(|row| (row.session.clone(), row.clone()))
            .collect::<BTreeMap<_, _>>();
        let snapshot = seq == 1 || self.sent.keys().any(|session| !next.contains_key(session));
        let rows = if snapshot {
            rows
        } else {
            rows.into_iter()
                .filter(|row| self.sent.get(&row.session) != Some(row))
                .collect()
        };
        if !snapshot && rows.is_empty() {
            return Ok(None);
        }
        let line = plakous_host_protocol::wire::encode_line(
            &plakd_wire_types::v13::HostFrameV13::Directory {
                attachment,
                seq,
                snapshot,
                rows,
            },
        )?;
        self.sent = next;
        Ok(Some(line))
    }
}

/// A committed create compares only stored facts, never today's configuration,
/// filesystem or runner liveness. Requested profile ids are not persisted.
fn replays(
    existing: &crate::store::sessions::SessionRecord,
    creation: &plakous_hosted::host_service::wire::Creation<'_>,
) -> bool {
    existing.workspace_root.to_str() == Some(creation.workspace)
        && existing
            .runner
            .as_ref()
            .map_or("local", |runner| runner.runner_id.as_str())
            == creation.runner.runner_id
        && creation.template.is_none_or(|template| {
            existing
                .root_profile
                .as_ref()
                .and_then(|profile| profile.root_template.as_deref())
                == Some(template)
        })
        && creation.model.is_none_or(|model| {
            existing.account.as_deref() == Some(model.account.as_str())
                && existing.model.as_deref() == Some(model.model.as_str())
        })
        && creation.accounts.iter().all(|choice| {
            plakous_hosted::account::Vertical::ALL
                .into_iter()
                .find(|kind| kind.as_str() == choice.kind)
                .and_then(|kind| existing.chosen_account(kind))
                .as_deref()
                == Some(choice.account.as_str())
        })
}

/// The session a `new_session` request creates: a name-based uuid of the
/// request in this host's namespace (its `host-id`, itself a uuid), so a
/// retry of the request names the same session. SHA-1 as RFC 9562's v5.
fn session_for_request(host_id: &str, request: uuid::Uuid) -> String {
    let namespace = uuid::Uuid::parse_str(host_id).unwrap_or(uuid::Uuid::nil());
    name_based(namespace, request.as_bytes())
        .hyphenated()
        .to_string()
}

/// RFC 9562's version 5 uuid of `name` in `namespace`.
fn name_based(namespace: uuid::Uuid, name: &[u8]) -> uuid::Uuid {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    digest.update(namespace.as_bytes());
    digest.update(name);
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest.finish().as_ref()[..16]);
    uuid::Builder::from_sha1_bytes(bytes).into_uuid()
}

/// Spec 02 §4.4.1: the fill picks every used kind's account before the
/// route, wire and probe resolve. An advanced model override is the root
/// kind's explicit choice.
fn creation_fill(
    config: &crate::product_config::ProductConfig,
    creation: &plakous_hosted::host_service::wire::Creation<'_>,
    context: &crate::home::paths::PlakPaths,
    custody: &crate::gateway::HostCustody,
) -> Result<crate::account_choice::FilledChoices, RequestRefusal> {
    let root_kind = match creation.model {
        Some(model) => Some(
            model
                .account
                .parse::<plakous_hosted::account::AccountRef>()
                .map_err(|_| RequestRefusal::BindingRefused {
                    kind: plakous_host_protocol::wire::BindingRefusalKind::ModelUnavailable,
                })?
                .vertical()
                .as_str()
                .to_owned(),
        ),
        None => crate::account_choice::root_kind(config),
    };
    let mut explicit = creation.accounts.to_vec();
    if let (Some(model), Some(kind)) = (creation.model, root_kind.as_ref()) {
        explicit.push(plakous_host_protocol::wire::AccountChoice {
            kind: kind.clone(),
            account: model.account.clone(),
        });
    }
    let mut kinds = crate::account_choice::profile_kinds(config);
    kinds.extend(root_kind.clone());
    crate::account_choice::fill(
        &kinds,
        root_kind.as_deref(),
        &explicit,
        &crate::account_choice::ready_catalog(context, custody)
            .map_err(|detail| RequestRefusal::SessionUnavailable { detail })?,
        crate::account_choice::FillMode::Require,
    )
}

/// The record `new_session` saves for `session`: a new session in
/// `workspace` on `template`'s binding, or the workspace's `[root] agent`
/// when none is named, as `plakd agent` with no overrides seeds one.
fn new_record(
    services: &Services,
    creation: &plakous_hosted::host_service::wire::Creation<'_>,
    validated: placement::Validated,
    session: &str,
) -> Result<crate::store::sessions::SessionRecord, RequestRefusal> {
    use plakous_host_protocol::wire::BindingRefusalKind;
    let binding = |kind| RequestRefusal::BindingRefused { kind };
    let workspace = validated.workspace;
    let paths = services
        .paths()
        .map_err(|failure| RequestRefusal::SessionUnavailable {
            detail: failure.message().to_owned(),
        })?;
    let context = if validated.runner.is_some() {
        crate::home::paths::PlakPaths::explicit(paths.home().to_owned())
    } else {
        paths.for_workspace(&workspace)
    };
    let mut config = crate::commands::support::admit_product_config(&context, &mut std::io::sink())
        .map_err(|_| binding(BindingRefusalKind::Configuration))?;
    if let Some(profile) = creation.profile {
        config = crate::profiles::prepare_wire(&config, context.home(), profile)
            .map_err(|_| binding(BindingRefusalKind::UnknownProfile))?
            .config;
    }
    if let Some(template) = creation.template {
        if !config.templates.contains_key(template) {
            return Err(binding(BindingRefusalKind::UnknownTemplate));
        }
        config.root_agent = Some(template.to_owned());
    }
    if let Some(model) = creation.model
        && let Some(template) = config
            .root_agent
            .as_ref()
            .and_then(|name| config.templates.get_mut(name))
    {
        template.account.clone_from(&model.account);
        template.model.clone_from(&model.model);
    }
    let custody = services
        .custody()
        .map_err(|failure| RequestRefusal::SessionUnavailable {
            detail: failure.message().to_owned(),
        })?;
    let filled = creation_fill(&config, creation, &context, &custody)?;
    let account: Option<plakous_hosted::account::AccountRef> = filled
        .root_account
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|_| binding(BindingRefusalKind::ModelUnavailable))?;
    let selected_model = creation.model.map(|model| model.model.clone());
    let platform = account.as_ref().and_then(|account| {
        plakous_hosted::binding::PlatformProvider::for_account(account.as_str())
    });
    let wire = account
        .as_ref()
        .filter(|account| account.vertical() == plakous_hosted::account::Vertical::OpenRouter)
        .map(|_| crate::product_config::ProductWireBinding::resolve(config.default_protocol()));
    let mut record = crate::commands::agent::new_agent_record(
        &config,
        workspace,
        account,
        None,
        platform,
        wire,
        selected_model,
        None,
        false,
        None,
        Some(validated.probe.as_ref()),
    )
    .map_err(|_| binding(BindingRefusalKind::ModelUnavailable))?;
    record.account_choices = filled.choices;
    record.runner = validated.runner;
    record.root_profile = Some(plakous_hosted::sessions::RootProfile {
        root_template: config.root_agent.clone(),
        working_set: config
            .working_set
            .names()
            .iter()
            .map(|name| name.as_str().to_owned())
            .collect(),
    });
    crate::admission::admit_session(&record)
        .map_err(|_| binding(BindingRefusalKind::IncompatibleComposition))?;
    session.clone_into(&mut record.id);
    record.create_operation_id = format!("plak:create:{session}");
    record.node = plakous_hosted::sessions::SessionNode::genesis(session);
    Ok(record)
}

/// Opens `session` in its own workspace, as `plakd agent` opens it with no
/// overrides, on a host worker that releases it once idle.
fn open_session(
    services: &Services,
    session: &str,
    idle_release: std::time::Duration,
    workers: &SharedSessionWorkers,
) -> CliResult<OpenedSession<PlakExtension>> {
    let record = services
        .session_records()?
        .load(session)
        .map_err(CliFailure::new)?;
    let context = if record.runner.is_some() {
        services
            .paths()?
            .for_remote_workspace(&record.workspace_root)
    } else {
        services.paths()?.for_workspace(&record.workspace_root)
    };
    eprintln!("plakd host: opening session {session}");
    // A session `new_session` made has no runtime session until its first
    // open, by this host or any face, creates it.
    let mut host = crate::commands::agent::run_agent_after_admission(
        services,
        Some(&context),
        crate::commands::agent::AgentSession::Resume(session.to_owned()),
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        Vec::new(),
    )
    .inspect_err(|failure| {
        eprintln!(
            "plakd host: session {session} did not open: {}",
            failure.message()
        );
    })?;
    let attachments = AttachmentCount::default();
    if let Some(registry) = services.terminal_registry() {
        registry
            .retain_holds(session, &attachments)
            .map_err(CliFailure::new)?;
    }
    host.idle_release = Some(IdleRelease {
        after: idle_release,
        attachments: attachments.clone(),
    });
    let root = plakous_hosted::host_service::wire::session_root(&host);
    let session_id = host.session.id.clone();
    let state_roots = host.state_roots.clone();
    let pending_roots = state_roots.clone();
    let pending_tree = host.session.node.tree_id.clone();
    let (actions, events, worker) = spawn_keyed_host_worker(host, workers)?;
    eprintln!("plakd host: opened session {session}");
    Ok(OpenedSession {
        runner_pending: Some(Arc::new(move || {
            pending_roots.tree_runner_stop_pending(&pending_tree)
        })),
        root,
        session_id,
        actions,
        events,
        worker,
        attachments,
        roots: Box::new(move |id| session_root_of(&state_roots, id)),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    #[test]
    fn directory_reads_never_load_a_tree_or_open_a_product_store() {
        let (_home, paths) = crate::home::paths::PlakPaths::isolated_test_home();
        let mut record = crate::store::sessions::SessionRecord::new(paths.home().to_owned());
        let mut store = ProductStore::open(&paths).unwrap();
        store.commit(&mut record).unwrap();
        let sessions =
            ProductSessions::new(&Services::for_home(paths.clone()), None, None).unwrap();
        // The first projection is built off the start, then read from memory.
        sessions.directory.settle();
        let opens = crate::store::open_counts::get(&paths.product_database());
        #[cfg(feature = "test-support")]
        let loads = plakous_recursive_subagents_store::test_support::tree_load_count(
            &paths.subagents_database(),
        );
        for include_archived in [false, true] {
            for _ in 0..3 {
                let rows = sessions.rows(None, None, include_archived).unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].session, record.id);
            }
        }
        assert_eq!(
            crate::store::open_counts::get(&paths.product_database()),
            opens
        );
        #[cfg(feature = "test-support")]
        assert_eq!(
            plakous_recursive_subagents_store::test_support::tree_load_count(
                &paths.subagents_database()
            ),
            loads
        );
    }

    #[test]
    fn directory_revalidation_repairs_a_product_write_without_a_notice() {
        let (_home, paths) = crate::home::paths::PlakPaths::isolated_test_home();
        let mut record = crate::store::sessions::SessionRecord::new(paths.home().to_owned());
        ProductStore::open(&paths)
            .unwrap()
            .commit(&mut record)
            .unwrap();
        let sessions =
            ProductSessions::new(&Services::for_home(paths.clone()), None, None).unwrap();
        let row = || sessions.rows(None, None, false).unwrap().remove(0);
        let original = row();
        let raw = rusqlite::Connection::open(paths.product_database()).unwrap();
        raw.execute(
            "UPDATE sessions SET title_override='without a notice' WHERE id=?1",
            [&record.id],
        )
        .unwrap();
        assert_eq!(row(), original);
        sessions.directory.tick();
        assert_eq!(row().title.as_deref(), Some("without a notice"));
    }

    #[test]
    fn unreadable_row_is_omitted_without_hiding_healthy_rows_and_returns_after_repair() {
        for activity_unreadable in [true, false] {
            let (temporary, paths) = crate::home::paths::PlakPaths::isolated_test_home();
            let services = Services::for_home(paths.clone());
            let store = services.session_records().unwrap();
            let mut broken =
                crate::store::sessions::SessionRecord::new(temporary.path().join("broken"));
            let mut healthy =
                crate::store::sessions::SessionRecord::new(temporary.path().join("healthy"));
            store.save(&mut broken).unwrap();
            store.save(&mut healthy).unwrap();
            let product = ProductSessions::new(&services, None, None).unwrap();
            let database = if activity_unreadable {
                let database = rusqlite::Connection::open(paths.product_database()).unwrap();
                database.execute(
                    "INSERT INTO host_intents(session_id,kind,anchor,ordinal,value) VALUES(?1,'interrupt_cause',0,0,'\"invalid\"')",
                    [&broken.id],
                ).unwrap();
                assert!(store.load_intents(&broken.id).is_err());
                database
            } else {
                let database = rusqlite::Connection::open(paths.subagents_database()).unwrap();
                database.execute(
                    "INSERT INTO agent_tree_custody(tree_id,fence,host_id,host_instance,host_name,claimed_at,renewed_at,released) VALUES(?1,1,'h','not an instance','m',0,0,0)",
                    [&broken.node.tree_id],
                ).unwrap();
                assert!(product.elsewhere(&broken.node.tree_id, None).is_err());
                database
            };
            product.directory.gap();
            for _ in 0..2 {
                let rows = product.rows(None, None, false).unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].session, healthy.id);
            }
            if activity_unreadable {
                database
                    .execute(
                        "DELETE FROM host_intents WHERE session_id = ?1",
                        [&broken.id],
                    )
                    .unwrap();
            } else {
                database
                    .execute(
                        "DELETE FROM agent_tree_custody WHERE tree_id = ?1",
                        [&broken.node.tree_id],
                    )
                    .unwrap();
            }
            product.directory.gap();
            assert_eq!(product.rows(None, None, false).unwrap().len(), 2);
        }
    }

    #[test]
    fn directory_profile_uses_the_same_workspace_overlay_as_the_attached_session() {
        use plakous_recursive_subagents::tree::TreeStore as _;
        let (temporary, paths) = crate::home::paths::PlakPaths::isolated_test_home();
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir_all(workspace.join(".git")).unwrap();
        std::fs::create_dir_all(workspace.join(".plak/agents")).unwrap();
        std::fs::write(
            workspace.join(".plak/agents/codex-default-root.toml"),
            "account = \"codex\"\nmodel = \"workspace-only-model\"\ndescription = \"overlay\"\n",
        )
        .unwrap();
        let context = paths.for_workspace(&workspace);
        crate::product_config::project_trust::trust(&context, &workspace).unwrap();
        let config = crate::product_config::ProductConfig::load(&context).unwrap();
        let prepared =
            crate::profiles::prepare_wire(&config, paths.home(), "codex-default").unwrap();
        let services = Services::for_home(paths.clone());
        let product = ProductSessions::new(&services, None, None).unwrap();
        let mut record = crate::store::sessions::SessionRecord::new(workspace.clone());
        record.account = Some(prepared.root.account.clone());
        record.model = Some(prepared.root.model.clone());
        record.effort = prepared.root.effort.clone();
        record.plakous_locator = Some(
            format!(
                "{}/{}/{}",
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4()
            )
            .parse()
            .unwrap(),
        );
        services
            .session_records()
            .unwrap()
            .save(&mut record)
            .unwrap();
        let mut tree = ProductAgentTree::bootstrap_root_for_test(
            &record.node.tree_id,
            &record.node.agent_id,
            "owner",
            workspace.clone(),
            &prepared.root.model,
            plakous_hosted::agent_tree_protocol::WriterMode::SingleLease,
        )
        .unwrap();
        tree.acknowledge_revision(product.tree.save_in_custody(&tree).unwrap());
        product.directory.settle();
        let expected = crate::shell::settings::session_profile(
            &config,
            paths.home(),
            &plakous_hosted::runtime::SurfaceSession {
                runner: None,
                id: record.id.clone(),
                account: record.account.clone(),
                model: record.model.clone(),
                effort: record.effort.clone(),
                service_tier: record
                    .target_selection
                    .native_service_tier()
                    .map(str::to_owned),
                workspace,
                roster: Some(tree.current_epoch().clone()),
                root_template: None,
                live_children: false,
                mcp: None,
                account_choices: BTreeMap::new(),
            },
        );
        let actual = product.rows(None, None, false).unwrap().remove(0);
        assert_eq!(actual.profile.as_deref(), Some(expected.id.as_str()));
        assert_eq!(actual.differences, expected.differences);
        let runtime_inspections = || {
            product
                .directory
                .runtime_inspections
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        assert_tree_saves_do_not_inspect_runtime(&product, &mut tree, runtime_inspections);
        // Save through the filesystem, not through a product config notice.
        std::fs::write(
            context.project_agents_dir().unwrap().join("codex-default-root.toml"),
            "account = \"codex\"\nmodel = \"out-of-band-fixture-model\"\ndescription = \"overlay\"\n",
        ).unwrap();
        assert_eq!(actual, product.rows(None, None, false).unwrap().remove(0));
        product.directory.tick();
        let refreshed = product.rows(None, None, false).unwrap().remove(0);
        assert_ne!(refreshed.differences, actual.differences);
        let before_record = runtime_inspections();
        record.title = Some("record update".into());
        services
            .session_records()
            .unwrap()
            .save(&mut record)
            .unwrap();
        product.directory.settle();
        assert_eq!(runtime_inspections(), before_record + 1);
    }

    fn assert_tree_saves_do_not_inspect_runtime(
        product: &ProductSessions,
        tree: &mut ProductAgentTree,
        inspections: impl Fn() -> usize,
    ) {
        use plakous_recursive_subagents::tree::TreeStore as _;

        let before = inspections();
        assert!(before > 0, "the product revision required inspection");
        for advance in [0, 1] {
            tree.revision += advance;
            tree.acknowledge_revision(product.tree.save_in_custody(tree).unwrap());
            product.directory.settle();
            assert_eq!(
                inspections(),
                before,
                "a tree save is not a product activity refresh"
            );
        }
    }

    #[test]
    fn directory_rows_survive_missing_runtime_and_unreadable_configuration() {
        let (temporary, paths) = crate::home::paths::PlakPaths::isolated_test_home();
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let services = Services::for_home(paths.clone());
        let records = services.session_records().unwrap();
        let mut healthy = crate::store::sessions::SessionRecord::new(workspace.clone());
        records.save(&mut healthy).unwrap();
        let mut broken = crate::store::sessions::SessionRecord::new(workspace);
        broken.plakous_locator = Some(
            format!(
                "{}/{}/{}",
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4()
            )
            .parse()
            .unwrap(),
        );
        records.save(&mut broken).unwrap();
        // A host latches custody at startup, before the config breaks.
        services.custody().unwrap();
        std::fs::write(paths.config_file(), "[invalid").unwrap();
        let product = ProductSessions::new(&services, None, None).unwrap();
        assert_eq!(
            product.console.switches(),
            plakd_wire_types::console::ConfiguredSwitches {
                web_accounts_read: false,
                web_config_read: false,
                web_credentials_write: false,
                web_config_write: false,
                web_files_read: false,
                web_terminal: false,
            }
        );
        let rows = product.rows(None, None, false).unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.activity_seq, 0);
            assert_eq!(
                row.runner_status,
                plakous_host_protocol::wire::RunnerStatus::Unknown
            );
            assert_eq!(row.profile.as_deref(), Some("custom"));
            assert_eq!(
                row.differences,
                [plakous_host_protocol::views::ProfileDifference::Roster]
            );
        }
    }

    #[test]
    fn opening_local_before_daemon_readiness_never_falls_back_to_direct_execution() {
        let (temporary, paths) = crate::home::paths::PlakPaths::isolated_test_home();
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let paths = paths.for_workspace(&workspace);
        let services = Services::for_home(paths.clone());
        services
            .runners()
            .configure(plakous::runner::ConfiguredRunner {
                runner_id: "local".into(),
                names: vec!["local".into()],
            });
        let mut record = crate::store::sessions::SessionRecord::new(workspace);
        record.account = Some("codex".into());
        record.model = Some("gpt-test".into());
        record.root_profile = Some(plakous_hosted::sessions::RootProfile {
            root_template: None,
            working_set: Vec::new(),
        });
        services
            .session_records()
            .unwrap()
            .save(&mut record)
            .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let product =
            ProductSessions::new(&services, None, Some(runtime.handle().clone())).unwrap();
        let Err(failure) = product.open(&record.id) else {
            panic!("an unready local daemon must not admit a direct runtime");
        };
        assert!(
            matches!(
                product.refusal(&record.id, &failure),
                RequestRefusal::PlacementRefused { .. }
            ),
            "{failure}"
        );
        assert!(!paths.runtime_database().exists());
        assert!(
            services
                .session_records()
                .unwrap()
                .load(&record.id)
                .unwrap()
                .plakous_locator
                .is_none()
        );
    }

    #[test]
    fn committed_creation_replay_reads_only_stored_facts_not_aliases_profiles_or_paths() {
        use plakous_host_protocol::wire::{CreationModel, RunnerLabel};
        use plakous_hosted::host_service::wire::Creation;
        let mut saved = crate::store::sessions::SessionRecord::new("/missing/work".into());
        saved.account = Some("claude/work".into());
        saved.model = Some("frozen-model".into());
        saved.root_profile = Some(plakous_hosted::sessions::RootProfile {
            root_template: Some("saved-root".into()),
            working_set: vec!["saved-worker".into()],
        });
        saved.runner = Some(plakous_hosted::sessions::RunnerDisplay {
            name: "old-name".into(),
            runner_id: "saved-id".into(),
            workspace_root: "/missing/work".into(),
            workspace_cwd: "/missing/work".into(),
        });
        let runner = RunnerLabel {
            name: "new-name".into(),
            runner_id: "saved-id".into(),
        };
        let mut replay = Creation {
            runner: &runner,
            workspace: "/missing/work",
            profile: Some("removed-profile"),
            template: None,
            model: None,
            accounts: &[],
            request_id: "unused",
        };
        assert!(replays(&saved, &replay));
        replay.profile = None;
        replay.template = Some("saved-root");
        let model = CreationModel {
            account: "claude/work".into(),
            model: "frozen-model".into(),
        };
        replay.model = Some(&model);
        assert!(replays(&saved, &replay));
        replay.template = Some("replacement-root");
        assert!(!replays(&saved, &replay));
        replay.template = None;
        replay.workspace = "/missing/../work";
        assert!(!replays(&saved, &replay));
        replay.workspace = "/missing/work";
        let replacement = RunnerLabel {
            name: "old-name".into(),
            runner_id: "replacement-id".into(),
        };
        replay.runner = &replacement;
        assert!(!replays(&saved, &replay));
        replay.runner = &runner;
        let changed_model = CreationModel {
            account: "claude/work".into(),
            model: "other-model".into(),
        };
        replay.model = Some(&changed_model);
        assert!(!replays(&saved, &replay));
    }

    /// One request names one session, in the shape every store admits, and
    /// a host-created one; another request, or another host, names another.
    #[test]
    fn a_request_names_one_session_per_host() {
        let host = "6f1c6b0e-3d2a-4c1e-9b7a-0d6e2f4a8c11";
        let request = uuid::Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
        let session = session_for_request(host, request);
        assert_eq!(session, session_for_request(host, request));
        assert_eq!(
            plakous_hosted::sessions::canonical_product_session_id(&session),
            Ok(session.as_str())
        );
        let other = uuid::Uuid::parse_str("00000000-0000-4000-8000-000000000002").unwrap();
        assert_ne!(session, session_for_request(host, other));
        assert_ne!(
            session,
            session_for_request("0e2a6b1c-1111-4c1e-9b7a-0d6e2f4a8c11", request)
        );
        // The DNS namespace's published vector.
        let dns = uuid::Uuid::parse_str("6ba7b810-9dad-11d1-80b4-00c04fd430c8").unwrap();
        assert_eq!(
            name_based(dns, b"python.org").to_string(),
            "886313e1-3b8a-5372-9b90-0c9aee199e5d"
        );
    }

    /// A session another process holds runs its tools there; any other is
    /// this host's.
    #[test]
    fn a_rows_environment_is_its_holders() {
        assert_eq!(environment_of(false), SessionEnvironment::Host);
        assert_eq!(environment_of(true), SessionEnvironment::Cli);
    }

    /// The scan opens what continues by itself, and a held loss only under
    /// `continue`; never a stopped or a clear root.
    #[test]
    fn the_start_scan_opens_what_continues_by_itself() {
        for continue_losses in [false, true] {
            for (standing, owed) in [
                (RootStanding::Clear, false),
                (RootStanding::Stopped, false),
                (
                    RootStanding::Continuing {
                        handoff: true,
                        held: true,
                    },
                    true,
                ),
                (
                    RootStanding::Continuing {
                        handoff: false,
                        held: false,
                    },
                    true,
                ),
                (
                    RootStanding::Continuing {
                        handoff: false,
                        held: true,
                    },
                    continue_losses,
                ),
            ] {
                assert_eq!(
                    owes_open(standing, continue_losses),
                    owed,
                    "{standing:?} under continue={continue_losses}"
                );
            }
        }
    }

    #[test]
    fn a_rows_activity_reads_stop_and_a_held_loss_only() {
        assert_eq!(activity_of(RootStanding::Clear), SessionActivity::Idle);
        assert_eq!(activity_of(RootStanding::Stopped), SessionActivity::Stopped);
        assert_eq!(
            activity_of(RootStanding::Continuing {
                handoff: false,
                held: true
            }),
            SessionActivity::HeldAfterLoss
        );
        // A handoff continues by itself, and a decided loss is pending.
        for (handoff, held) in [(true, true), (false, false), (true, false)] {
            assert_eq!(
                activity_of(RootStanding::Continuing { handoff, held }),
                SessionActivity::Continuing
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "offline product session fixtures")]
mod attention_tests;

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "crash contract tests"
)]
mod crash_tests;
