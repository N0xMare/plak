//! Line setup: builds a line's agent from its binding, its settings
//! revision and the tree's grants, over the account's provider route
//! (spec 02 §4.8). The host supplies only what reaches outside the object,
//! through [`SetupHost`].

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use plakd_wire_types::HostedSettings;
use plakd_wire_types::hosted_settings::HostedTemplate;
use plakous::agent::{AgentBuilder, AgentRequestPolicy};
use plakous::anthropic::AnthropicApiModel;
use plakous::codemode::{CellStore, CodeMode, CodeModeTools};
use plakous::external_agents::{AmpExternalAgent, ExternalAgentsPack};
use plakous::gateway::{GatewayCustody, SensitiveBytes};
use plakous::mcp::{McpError, McpErrorKind};
use plakous::model::{
    Clock, ConfiguredTool, GenerationLimits, ReasoningEffort, ReasoningEffortDisposition,
    ReasoningPolicy, SessionLineage,
};
use plakous::openai::OpenAiPlatformModelFacts;
use plakous::runtime::Runtime;
use plakous::subscriptions::{
    CatalogShare, CodexCatalogSnapshot, GatewayCodexCatalog, NativeToolMode, SubscriptionGateClock,
    TurnScopedSubscriptionRequestGate, XaiCatalogSnapshot,
};
use plakous::tools::runner::RunnerBackend;
use plakous::tools::web::{
    FetchUrlLimits, FetchUrlPack, ImageGenFuture, ImageGenPack, ImageGenPort, ImageGenRequest,
    RetrievalKind, RetrievalOptions, RetrievalPort, WebTool, WebToolPack,
};
use plakous::tools::{
    DeferredCatalog, DeferredTool, ExecutionBackendDescriptor, JobConfig, LocalJobHost, ProbeError,
    ToolPack as _, ToolRegistryBuilder, WorkspacePolicy, WorkspaceProbe, deferred_for_role,
    partition_by_exposure,
};

use super::actor::{ConfigureFailure, HostError, LineHost, SetupTimes};
use super::codemode::NestedTool;
use super::history::{self, HistoryPort};
use super::link::RunnerTools;
use super::policy::{self, LineProjectionAdmission};
use super::routes::{
    Route, RoutePorts, anthropic, claude, codex, credential_headers, grok, openai, openai_compat,
    openai_model, openrouter, subscription_failure, xai, xai_model,
};
use super::tools::{LineTools, ListingHome, Transport, Unresolved};
use super::topology::{self, TopologyPort};
use super::{LineBinding, composition, construct};
use crate::hosted::account::{AccountRef, Vertical, VerticalRoute as _};
use crate::hosted::line_settings::{Followed, api_row_mode, reachable, resolve_line};
use crate::hosted::tool_plan::{OptionalTool, image_gen_takes_size};
use crate::orchestration::tree::tool_surface::MACHINES_TOOL;
use plakd_wire_types::CompositionSelection;

/// What a host gives line setup: the line object's own database and wall
/// clock (as a [`LineHost`]), Home's shared catalogs, and the calls only
/// the platform can make.
pub trait SetupHost:
    LineHost + CatalogShare<CodexCatalogSnapshot> + CatalogShare<XaiCatalogSnapshot>
{
    /// The HTTP port to the credential gateway, whose relays name the line
    /// `label` for the gateway's audit.
    fn gateway(&self, label: &str) -> Transport;

    /// The caller key the gateway admits this host by.
    fn gateway_key(&self) -> SensitiveBytes;

    /// An MCP server's port when the gateway does not relay it: over the
    /// deployment's service binding `binding`, or the host's own fetch when
    /// it is empty.
    fn mcp(&self, binding: &str) -> Transport;

    /// The port `fetch_url` fetches public pages through.
    fn web(&self) -> Transport;

    /// Runs `work` after the configure returns, best effort.
    fn spawn(&self, work: LocalBoxFuture<'static, ()>);

    /// The runtime the agent runs on.
    fn runtime(&self) -> Arc<dyn Runtime + Send + Sync>;

    /// The monotonic clock a construction's subscription gate reads.
    fn gate_clock(&self) -> Arc<dyn SubscriptionGateClock>;

    /// The UTC clock the agent, its routes and its cells read.
    fn utc(&self) -> Arc<dyn Clock>;

    /// The deployment secret `name`, if the host holds one.
    fn secret(&self, name: &str) -> Option<String>;

    /// Where a Code Mode line keeps its cells, in the object's own storage.
    fn cell_store(&self) -> Result<Arc<dyn CellStore>, HostError>;

    /// Home's record of the deployment's MCP listings.
    fn listings(&self) -> std::rc::Rc<dyn ListingHome>;
}

/// What decoding one tool-result image may cost in the isolate: 60 MiB of
/// decoded pixels, which takes a 5120 x 2880 RGBA screenshot, and the
/// library's edge bound. A decode holds the source (at most the 16 MiB
/// workspace file bound), the pixels and a 2048-pixel downscale at once:
/// measured in workerd, a 16 MiB source at the cap peaks at 94 MiB of wasm
/// memory, which leaves the 128 MiB isolate room for the JavaScript heap.
const TOOL_IMAGE_DECODE: plakous::tools::DecodeLimits =
    plakous::tools::DecodeLimits::new(60 * 1024 * 1024, 16_384);

/// A configuration no retry can change.
pub fn refused(reason: impl std::fmt::Display) -> ConfigureFailure {
    ConfigureFailure::Refused(reason.to_string())
}

/// A configuration step that may succeed later.
pub fn transient(error: impl std::fmt::Display) -> ConfigureFailure {
    ConfigureFailure::Transient(host_error(error.to_string()))
}

/// A platform failure with `message`.
pub fn host_error(message: impl Into<String>) -> HostError {
    message.into().into()
}

/// The efforts a line on `model` can have, with `None` where its template can
/// leave the effort out. Refuses a model outside the reviewed table of its
/// route.
fn admitted_efforts(
    vertical: Vertical,
    model: &str,
) -> Result<Vec<Option<ReasoningEffort>>, &'static str> {
    use ReasoningEffort::{High, Low, Max, Medium, Ultra, XHigh};
    let named = match vertical {
        Vertical::OpenAi => OpenAiPlatformModelFacts::from_model_id(model)
            .and_then(|_| openai_model(model))
            .ok_or("model is not a reviewed OpenAI Platform model")?
            .efforts()
            .to_vec(),
        Vertical::Anthropic => AnthropicApiModel::bundled(model)
            .map_err(|_| "model is not a reviewed Anthropic API model")?
            .efforts()
            .to_vec(),
        Vertical::XaiApi => xai_model(model)
            .ok_or("model is not a reviewed xAI API model")?
            .efforts()
            .to_vec(),
        Vertical::Claude => plakous::anthropic::claude_enrollment(model)
            .ok_or("model is not an enrolled Claude subscription model")?
            .efforts
            .clone(),
        Vertical::Grok => match plakous::xai::subscription_model_reasoning_effort_options(model) {
            [] => return Err("model is not an enrolled Grok subscription model"),
            efforts => efforts.to_vec(),
        },
        // What the route can send. The live catalog, read through the
        // gateway, admits the model and its own efforts when the route
        // configures.
        Vertical::Codex => vec![Low, Medium, High, XHigh, Max],
        Vertical::OpenRouter => vec![Low, Medium, High, XHigh, Max, Ultra],
        // A compatible Chat endpoint binds a model literal without an
        // effort or a catalog; the settings' `openai_compat` table admits it.
        Vertical::OpenAiCompat => Vec::new(),
    };
    let omitted = matches!(vertical, Vertical::OpenRouter | Vertical::OpenAiCompat);
    Ok(named
        .into_iter()
        .map(Some)
        .chain(omitted.then_some(None))
        .collect())
}

fn admit_effort(
    admitted: &[Option<ReasoningEffort>],
    effort: Option<ReasoningEffort>,
) -> Result<(), &'static str> {
    if !admitted.contains(&effort) {
        return Err("this route requires a template effort the model publishes");
    }
    Ok(())
}

/// Refuses settings with a template that [`configure`] refuses whatever the
/// provider answers. What only a provider's live catalog tells passes, such as
/// a Codex or `OpenRouter` model.
///
/// A route's table can change after a template was `stored`, which must not
/// block other changes. So a template passes that is stored with the same
/// account, model, effort and tier and the same first fault, unless a profile
/// newly reaches it or newly has it as its root: a spawn can fail alone, but
/// a root fails every session. Answers with the faults that passed.
///
/// # Errors
/// Names the template and the reason its line would give.
pub fn admit_templates(
    settings: &HostedSettings,
    stored: Option<&HostedSettings>,
) -> Result<Vec<String>, String> {
    let same = |old: &HostedTemplate, new: &HostedTemplate| {
        old.account == new.account
            && old.model == new.model
            && old.effort == new.effort
            && old.processing_tier == new.processing_tier
    };
    let mut kept = Vec::new();
    for (name, template) in &settings.templates {
        let Err(reason) = admit_template(settings, template) else {
            continue;
        };
        let known = stored.is_some_and(|stored| {
            stored.templates.get(name).is_some_and(|old| {
                same(old, template) && admit_template(stored, old).as_ref() == Err(&reason)
            }) && profile_uses(settings, name).is_subset(&profile_uses(stored, name))
        });
        let fault = format!("template `{name}`: {reason}");
        if !known {
            return Err(fault);
        }
        kept.push(fault);
    }
    Ok(kept)
}

/// The profiles that reach the template `name`, each with `false`, and those
/// that have it as their root, with `true`. `None` is the default profile.
fn profile_uses<'a>(
    settings: &'a HostedSettings,
    name: &str,
) -> std::collections::BTreeSet<(Option<&'a str>, bool)> {
    let named = settings.profiles.iter();
    std::iter::once((None, &settings.default_profile))
        .chain(named.map(|(id, profile)| (Some(id.as_str()), profile)))
        .flat_map(|(id, profile)| {
            let start = profile.root.iter().chain(&profile.working_set);
            let reached = reachable(settings, start).contains(name);
            let root = profile.root.as_deref() == Some(name);
            let uses = [reached.then_some((id, false)), root.then_some((id, true))];
            uses.into_iter().flatten()
        })
        .collect()
}

fn admit_template(settings: &HostedSettings, template: &HostedTemplate) -> Result<(), String> {
    let account: AccountRef = template
        .account
        .parse()
        .map_err(|_| "invalid line account".to_owned())?;
    let efforts = admitted_efforts(account.vertical(), &template.model)?;
    let row = Followed::Row(NativeToolMode::Direct);
    let line = resolve_line(settings, template, account, "runner", None, false, row)
        .map_err(|error| error.to_string())?;
    Ok(admit_effort(&efforts, line.effort)?)
}

/// Builds the line's agent over the account's route, custodied by the
/// gateway through `host`'s gateway transport. Gateway v3 is required by
/// the custody client; nothing falls back to a direct request. The settings
/// template supplies effort, the prompt and the turn bounds; the route
/// supplies the output bound; the tree supplies the granted tools.
pub async fn configure<H: SetupHost>(
    host: &H,
    binding: &LineBinding,
    settings: &HostedSettings,
    topology: &TopologyPort,
    history: &HistoryPort,
    runner: RunnerTools,
    os: Option<String>,
    line_tools: &LineTools,
    existing_line: bool,
    setup: &SetupTimes,
) -> Result<AgentBuilder, ConfigureFailure> {
    let now = || host.now_ms();
    let database = host.database();
    let account: AccountRef = binding
        .account
        .parse()
        .map_err(|_| refused("invalid line account"))?;
    let efforts = admitted_efforts(account.vertical(), &binding.model).map_err(refused)?;
    let gateway = GatewayCustody::with_http_transport(
        host.gateway(&binding.label),
        host.gateway_key(),
        credential_headers,
    )
    .map_err(transient)?;
    // The settings' tools replace the deployment's `LINE_TOOLS`. A definition
    // no retry can fix refuses the line; a secret the deployment has yet to
    // configure may appear later.
    let settings_tools = line_tools
        .for_settings(settings.line_tools.as_ref(), &|name| host.secret(name))
        .map_err(|reason| match reason {
            Unresolved::Invalid(reason) => refused(reason),
            Unresolved::MissingSecret(reason) => transient(reason),
        })?;
    let line_tools = settings_tools.as_ref().unwrap_or(line_tools);
    let utc = host.utc();
    let template = binding.template.as_deref();
    let external_agents = !binding.spawned_child && line_tools.external_agents(template);
    // Each construction has its own subscription gate, as each native
    // session resolution did: auth and catalog reads draw on it, and each
    // root turn and compaction claims its own inference allowance from it.
    let subscription_gate = Arc::new(TurnScopedSubscriptionRequestGate::new(
        construct::subscription_request_limits().map_err(refused)?,
        host.gate_clock(),
    ));
    // A line keeps the composition it first resolved. Until it records one,
    // `plakous-default` follows the model row's tool mode, which a Codex
    // row reads from the account's catalog.
    let follows_row = binding.composition.or_else(|| {
        template
            .and_then(|name| settings.templates.get(name))
            .map(|template| template.composition)
    }) == Some(CompositionSelection::FollowCatalog);
    // The Codex route configures from the catalog read for the row, so one
    // configure reads it once.
    let mut codex_catalog = None;
    let followed = match composition::pinned(database).map_err(transient)? {
        Some(pinned) => Followed::Pinned(pinned),
        None if follows_row && account.vertical() == Vertical::Codex => {
            let since = now();
            let catalog = GatewayCodexCatalog::read_shared(
                &gateway,
                utc.clone(),
                account.as_str(),
                subscription_gate.clone(),
                host,
            )
            .await;
            setup.add("catalog", since, now());
            let catalog = catalog.map_err(subscription_failure)?;
            let mode = catalog
                .tool_mode(&binding.model)
                .map_err(subscription_failure)?
                .unwrap_or(NativeToolMode::Direct);
            codex_catalog = Some(catalog);
            Followed::Row(mode)
        }
        None => Followed::Row(api_row_mode(account.vertical(), &binding.model)),
    };
    let line = construct::resolve(settings, binding, account.clone(), followed).map_err(refused)?;
    composition::pin(database, line.composition).map_err(transient)?;
    admit_effort(&efforts, line.effort).map_err(refused)?;
    // A `code-mode-js` or `code-mode-py` line presents only its cells'
    // `exec` and `wait`; every tool its cells call registers apart, in
    // `cell_tools`.
    let mode = match line.composition {
        CompositionSelection::CodeModeJs => Some(CodeMode::Js),
        CompositionSelection::CodeModePy => Some(CodeMode::Py),
        CompositionSelection::Direct | CompositionSelection::FollowCatalog => None,
    };
    let ptc = mode.map(|mode| CodeModeTools {
        mode,
        custom: policy::custom_exec(account.vertical()),
    });
    let mut tools = ToolRegistryBuilder::default();
    let mut cell_tools = ToolRegistryBuilder::default();
    let mut nested = Vec::new();
    // The external agent tools a PTC line's cells call by their own names.
    let mut agents = Vec::new();
    // The names a cell's call of which the line answers again from its
    // record after a reset: the topology and runner coding tools.
    let mut replay_safe = std::collections::BTreeSet::new();
    let mut coding = std::collections::BTreeSet::new();
    let line_registry = if ptc.is_some() {
        &mut cell_tools
    } else {
        &mut tools
    };
    // Every agent's contracts end with the machines tool, which Home answers.
    // A line created before it has none and keeps the tools it was given.
    let (machines, granted): (Vec<_>, Vec<_>) = binding
        .tools
        .iter()
        .cloned()
        .partition(|contract| contract.name == MACHINES_TOOL);
    for contract in &machines {
        let registration = history::machines_registration(contract, history).map_err(refused)?;
        nested.push(
            NestedTool::from_json_registration(&registration)
                .map_err(refused)?
                .replay_safe(),
        );
        line_registry.register(registration).map_err(refused)?;
    }
    for registration in topology::topology_registrations(&granted, topology).map_err(refused)? {
        nested.push(super::codemode::topology_tool(
            registration.definition(),
            topology,
        ));
        replay_safe.insert(registration.name().as_str().to_owned());
        line_registry.register(registration).map_err(refused)?;
    }
    let (mut candidates, amp_names) = registry_candidates(
        binding.spawned_child,
        history,
        external_agents,
        &gateway,
        line_tools,
    )?;
    // A line on its runner gets the coding tools, which run there.
    let on_runner = runner.runner.is_some();
    if on_runner {
        // A cell calls them too; the line's runner journal answers a call id
        // it already ran with that run's answer.
        for registration in construct::register_coding(line_registry).map_err(refused)? {
            replay_safe.insert(registration.name().as_str().to_owned());
            coding.insert(registration.name().as_str().to_owned());
            nested.push(super::codemode::runner_tool(&registration).map_err(refused)?);
        }
    }
    let ports = register_optional_tools(
        &line.optional_tools,
        account.vertical(),
        settings,
        &mut candidates,
        &|| host.web(),
    )?;
    // The tree enforces each topology call's grant; a fenced child's tier
    // keeps it from writing files.
    // A cell's nested calls are admitted under the same policy.
    let tool_policy = if binding.spawned_child {
        policy::tier_policy(binding.tier)
    } else {
        Arc::new(plakous::tools::AlwaysAllowPolicy)
    };
    // Each nested call a cell makes shows as its own row in the tree.
    let cell_rows = super::codemode::cell_rows(topology, &utc);
    // A server Home keeps a listing for builds its tools at once; any other
    // is listed live, all at once. A server that cannot be listed is left
    // out degraded; a definition no request can fix refuses the line.
    let since = now();
    let listings = host.listings();
    let pinned_mcp = if existing_line {
        composition::pinned_mcp(database).map_err(transient)?
    } else {
        None
    };
    let (mcp, bound_mcp) = line_tools
        .mcp_tools(
            template,
            existing_line,
            pinned_mcp.as_ref(),
            &gateway,
            &|binding| host.mcp(binding),
            &listings,
            &|work| host.spawn(work),
        )
        .await
        .map_err(|error| match error.downcast_ref::<McpError>() {
            Some(mcp) if mcp.kind() == McpErrorKind::Definition => refused(&error),
            _ => transient(&error),
        })?;
    if !existing_line {
        composition::set_mcp(database, &bound_mcp).map_err(transient)?;
    }
    if !mcp.is_empty() {
        setup.add("mcp", since, now());
    }
    let mut mcp_nested = std::collections::BTreeMap::new();
    for candidate in mcp {
        mcp_nested.insert(
            candidate.tool.registration().name().as_str().to_owned(),
            candidate.nested,
        );
        candidates.push(candidate.tool);
    }
    // The line splits its candidates by the template's exposure.
    let (eager, deferred) = partition_by_exposure(candidates, &line_tools.exposure(template));
    for registration in eager {
        let name = registration.name().as_str().to_owned();
        if let Some(tool) = mcp_nested.remove(&name) {
            nested.push(tool);
        } else if ptc.is_some() && amp_names.contains(&name) {
            // A PTC line's cells call the external agent tools by their own
            // names, `spawn` and `send` included.
            agents.push(super::codemode::external_agent_tool(&registration).map_err(refused)?);
        }
        line_registry.register(registration).map_err(refused)?;
    }
    // A fenced child's catalog keeps only its read-only tools, so neither a
    // search nor a call ever names a mutating one.
    let role = if binding.spawned_child {
        policy::coding_role(binding.tier)
    } else {
        plakous::tools::CodingRole::Mutate
    };
    let deferred = Arc::new(
        deferred_for_role(
            DeferredCatalog::new(deferred, tool_policy.clone()).map_err(refused)?,
            role,
        )
        .map_err(refused)?,
    );
    let deferred_cells = if ptc.is_some() {
        NestedTool::deferred(&deferred).map_err(refused)?
    } else {
        if !deferred.is_empty() {
            for registration in deferred.registrations().map_err(refused)? {
                tools.register(registration).map_err(refused)?;
            }
        }
        Vec::new()
    };
    // The cells bind once their tools' surface compiles with the route.
    let cells = if let Some(ptc) = ptc {
        // A cell calls the topology, MCP and external agent tools by their
        // own names and gets their results as values; it calls the coding
        // tools under the route's names.
        let direct = nested
            .into_iter()
            .filter(|tool| !coding.contains(tool.name()))
            .chain(agents)
            .collect();
        let cells = super::codemode::CodeModeLine::new(
            ptc,
            host.cell_store().map_err(transient)?,
            &utc,
            &tool_policy,
            &cell_rows,
            line_tools.cell_heap(),
            replay_safe,
            direct,
        )
        .with_deferred(deferred_cells, &deferred)
        .map_err(refused)?;
        let cell_registry = cell_tools.freeze();
        for registration in cells.registrations(&cell_registry).map_err(refused)? {
            tools.register(registration).map_err(refused)?;
        }
        Some((cells, cell_registry))
    } else {
        None
    };
    let registry = tools.freeze();
    // Every registered tool is presented directly and executed locally, in
    // the canonical-name order of the agent's exposure map.
    let mut presented: Vec<ConfiguredTool> = registry
        .definitions()
        .iter()
        .map(|definition| ConfiguredTool::new(definition.clone()))
        .collect();
    presented.sort_by(|left, right| left.definition().name().cmp(right.definition().name()));
    let route = Route {
        gateway: &gateway,
        utc: utc.clone(),
        account: &account,
        model: &binding.model,
        effort: line.effort,
        processing_tier: line.processing_tier().map_err(refused)?,
        protocol: line.protocol,
        tools: presented,
        subscription_gate,
        codex_catalog,
        codex_share: host,
        grok_share: host,
        full_window: line.full_window,
        retrieval: ports.retrieval.is_some(),
        lineage: if binding.spawned_child {
            SessionLineage::SpawnedChild
        } else {
            SessionLineage::Root
        },
    };
    // Each route refuses what the settings fix and defers what the gateway,
    // its custody or discovery may recover.
    let since = now();
    let configured = provider_route(route, line.openai_compat.as_ref()).await;
    setup.add("route", since, now());
    let (configured, mut route_ports) = configured?;
    let reresolution = route_ports.reresolution.take();
    ports.connect(route_ports)?;
    let (workspace, backend) = if let Some(runner) = &runner.runner {
        (
            Arc::new(
                WorkspacePolicy::on_runner(
                    std::path::Path::new(&runner.placement.root),
                    std::path::Path::new(&runner.placement.cwd),
                    &RunnerValidated,
                )
                .map_err(refused)?,
            ),
            serde_json::from_value::<ExecutionBackendDescriptor>(runner.descriptor.clone())
                .map_err(refused)?,
        )
    } else {
        (
            Arc::new(WorkspacePolicy::without_workspace()),
            ExecutionBackendDescriptor::without_tools(),
        )
    };
    let sources = match &runner.runner {
        Some(runner) => runner.sources.registered().map_err(refused)?,
        None => Vec::new(),
    };
    let job_config = JobConfig::default();
    let bind_cells = cells
        .as_ref()
        .map(|(cells, _)| |surface: &plakous::tools::CompiledSurface| cells.bind(surface));
    let line_plan = construct::harness_plan(
        &line,
        settings.subagents,
        &configured,
        &registry,
        &workspace,
        &backend,
        runner.placement(),
        os.as_deref(),
        !binding.spawned_child,
        on_runner.then(|| construct::Coding {
            role: if binding.spawned_child {
                policy::coding_role(binding.tier)
            } else {
                plakous::tools::CodingRole::Mutate
            },
            sources: &sources,
            job_config,
        }),
        cells
            .as_ref()
            .zip(bind_cells.as_ref())
            .map(|((_, registry), bind)| construct::Cells { registry, bind }),
        &deferred,
    )
    .map_err(refused)?;
    let effective = configured.configuration().effective();
    // Native subscription sessions capped each turn's observation budget
    // from the route's admitted input ceiling.
    let subscription_input_ceiling = account.vertical().capability().native_provider().map(|_| {
        effective
            .descriptor()
            .context_contract()
            .map_or(0, |contract| contract.capacity().rule().input_ceiling())
    });
    let config = construct::agent_config(settings, subscription_input_ceiling);
    let effective = effective.behavior();
    let reasoning = match effective.reasoning_effort {
        ReasoningEffortDisposition::Disabled => ReasoningPolicy::Disabled,
        ReasoningEffortDisposition::Enabled(effort) => ReasoningPolicy::Enabled {
            effort: Some(effort),
        },
    };
    let policy = AgentRequestPolicy::new(
        GenerationLimits::new(effective.output_bound.bound(), Vec::new()).map_err(refused)?,
        reasoning,
    );
    // The settings revision is pinned, so the trigger is fixed for the line.
    let trigger = line.compaction_trigger_percent;
    let mut builder = AgentBuilder::new(configured, registry, workspace)
        .tool_policy(tool_policy)
        .harness_plan(line_plan.plan)
        .config(config)
        .compaction_trigger_percent(Some(Arc::new(move || trigger)))
        .request_policy(policy)
        .runtime(host.runtime())
        .clock(utc)
        .image_normalizer(Arc::new(plakous::tools::ToolImageDecoder::new(
            TOOL_IMAGE_DECODE,
        )))
        .job_config(job_config);
    // Past its catalog window a Codex or Grok line resolves its model again
    // through the gateway, on this construction's subscription gate.
    if let Some((reresolver, admitted_until)) = reresolution {
        builder = builder.model_reresolver(reresolver, admitted_until);
    }
    if let Some(projection) = line_plan.projection {
        builder = builder
            .projection_admission(Arc::new(LineProjectionAdmission::new(projection.clone())))
            .tool_projection(projection);
    }
    if let Some(runner) = runner.runner {
        let backend = RunnerBackend::new(runner.descriptor, runner.link)
            .map_err(refused)?
            .validated();
        // A job host lets a released session hand its promoted jobs to the
        // runner instead of stopping them.
        builder = plakous::agent::select_runner_backend(builder, Arc::new(backend))
            .job_host(Arc::new(LocalJobHost::new()));
    }
    Ok(builder)
}

/// The runner already validated the line's root and cwd when the line was
/// placed: each is canonical there, and is taken as is. A runner path is a
/// Unix path, absolute when rooted; `std` calls no path absolute on wasm32.
struct RunnerValidated;

// Only the selected provider needs space in the Wasm setup future.
#[inline(never)]
fn provider_route<'a>(
    route: Route<'a>,
    compat: Option<&'a crate::hosted::line_settings::OpenAiCompatRoute>,
) -> LocalBoxFuture<'a, Result<super::routes::Configured, ConfigureFailure>> {
    match route.account.vertical() {
        Vertical::OpenAi => Box::pin(openai(route)),
        Vertical::Anthropic => Box::pin(anthropic(route)),
        Vertical::XaiApi => Box::pin(xai(route)),
        Vertical::Claude => Box::pin(claude(route)),
        Vertical::Codex => Box::pin(codex(route)),
        Vertical::Grok => Box::pin(grok(route)),
        Vertical::OpenRouter => Box::pin(openrouter(route)),
        Vertical::OpenAiCompat => Box::pin(async move {
            openai_compat(route, compat)
                .await
                .map(|model| (model, RoutePorts::default()))
        }),
    }
}

#[inline(never)]
fn registry_candidates(
    spawned_child: bool,
    history: &HistoryPort,
    external_agents: bool,
    gateway: &GatewayCustody,
    line_tools: &LineTools,
) -> Result<(Vec<DeferredTool>, std::collections::BTreeSet<String>), ConfigureFailure> {
    // The optional packs' and MCP servers' tools, each under its deferred
    // namespace; the line's exposure decides which it presents.
    let mut candidates = Vec::new();
    // The external agent tools' names.
    let mut amp_names = std::collections::BTreeSet::new();
    // Root lines may read the home's session history; spawned children stay
    // scoped to their delegated task without cross-session history exposure.
    if !spawned_child {
        for registration in history::history_registrations(history).map_err(refused)? {
            candidates.push(DeferredTool::new("sessions", registration).returning_json());
        }
    }
    // A root line whose template opts in may hand work to Amp with the
    // gateway's `amp` token; the line holds no token. Registration sends
    // nothing: each call reads the account's facts, so a gateway without a
    // ready token answers that call alone and the line starts as before.
    if external_agents {
        let amp = AmpExternalAgent::through_gateway(gateway).map_err(refused)?;
        let mut pack = ExternalAgentsPack::new(vec![Arc::new(amp)]).map_err(refused)?;
        if let Some(mode) = line_tools.external_agent_default_mode() {
            pack = pack.with_default_agent_mode(mode);
        }
        for registration in pack.registrations().map_err(refused)? {
            // The line's menu presents nested-eligible tools.
            let registration = registration.nested_eligible();
            amp_names.insert(registration.name().as_str().to_owned());
            candidates.push(DeferredTool::new("amp", registration).returning_json());
        }
    }
    Ok((candidates, amp_names))
}

impl WorkspaceProbe for RunnerValidated {
    fn canonicalize(
        &self,
        path: &std::path::Path,
    ) -> Result<Option<std::path::PathBuf>, ProbeError> {
        Ok(path.has_root().then(|| path.to_path_buf()))
    }

    fn is_file(&self, _path: &std::path::Path) -> Result<bool, ProbeError> {
        Err(ProbeError::Unavailable)
    }

    fn tree_bytes(&self, _path: &std::path::Path) -> Result<Option<u64>, ProbeError> {
        Err(ProbeError::Unavailable)
    }
}

/// Registers the line's planned optional tools as native `plakd` bound them:
/// the hosted-retrieval wrappers in the route's vocabulary under the home's
/// `[tools.web_search]` and `[tools.x_search]` options, then `fetch_url`
/// over the host's public `web` port, then `image_gen`. The route's retrieval
/// and image ports exist only once the route is configured over the frozen
/// registry, so the wrappers and `image_gen` call through deferred ports the
/// route connects.
#[inline(never)]
fn register_optional_tools(
    optional: &[OptionalTool],
    vertical: Vertical,
    settings: &HostedSettings,
    tools: &mut Vec<DeferredTool>,
    web: &dyn Fn() -> Transport,
) -> Result<DeferredPorts, ConfigureFailure> {
    let mut wrappers = Vec::new();
    let mut fetch_url = false;
    let mut image_gen = false;
    for tool in optional {
        match tool {
            OptionalTool::WebSearch => wrappers.push(WebTool::WebSearch),
            OptionalTool::WebFetch => wrappers.push(WebTool::WebFetch),
            OptionalTool::XSearch => wrappers.push(WebTool::XSearch),
            OptionalTool::FetchUrl => fetch_url = true,
            OptionalTool::ImageGen => image_gen = true,
        }
    }
    let mut ports = DeferredPorts::default();
    if !wrappers.is_empty() {
        let port = Arc::new(DeferredRetrieval {
            kinds: wrappers.iter().map(|tool| tool.kind()).collect(),
            port: std::sync::OnceLock::new(),
        });
        let options = RetrievalOptions {
            web_search_max_uses: settings.tools.web_search_max_uses,
            allowed_domains: settings.tools.web_search_allowed_domains.clone(),
            blocked_domains: settings.tools.web_search_blocked_domains.clone(),
            allowed_x_handles: settings.tools.x_search_allowed_handles.clone(),
        };
        let pack = WebToolPack::new(wrappers, port.clone())
            .map_err(refused)?
            .with_options(options);
        for registration in pack.registrations().map_err(refused)? {
            tools.push(DeferredTool::new("web", registration));
        }
        ports.retrieval = Some(port);
    }
    if fetch_url {
        let pack = FetchUrlPack::over_fetch(
            FetchUrlLimits::default(),
            &format!("plak/{}", plakous::VERSION),
            web(),
        )
        .map_err(refused)?;
        for registration in pack.registrations().map_err(refused)? {
            tools.push(DeferredTool::new("web", registration));
        }
    }
    if image_gen {
        let port = Arc::new(DeferredImage {
            takes_size: image_gen_takes_size(vertical),
            port: std::sync::OnceLock::new(),
        });
        for registration in ImageGenPack::new(port.clone())
            .registrations()
            .map_err(refused)?
        {
            tools.push(DeferredTool::new("image", registration));
        }
        ports.image_gen = Some(port);
    }
    Ok(ports)
}

/// The deferred ports a line's optional tools call through.
#[derive(Default)]
struct DeferredPorts {
    retrieval: Option<Arc<DeferredRetrieval>>,
    image_gen: Option<Arc<DeferredImage>>,
}

impl DeferredPorts {
    /// Connects the configured route's ports. A planned tool the route has
    /// no port for refuses the line rather than leaving the tool dead.
    fn connect(&self, route: RoutePorts) -> Result<(), ConfigureFailure> {
        if let Some(deferred) = &self.retrieval {
            let port = route
                .retrieval
                .filter(|port| {
                    deferred
                        .kinds
                        .iter()
                        .all(|kind| port.kinds().contains(kind))
                })
                .ok_or_else(|| {
                    refused("this route has no hosted retrieval for the line's tools")
                })?;
            let _ = deferred.port.set(port);
        }
        if let Some(deferred) = &self.image_gen {
            let port = route
                .image_gen
                .ok_or_else(|| refused("this route has no image generation"))?;
            // `image_gen`'s schema was shaped before the port existed.
            if port.takes_size() != deferred.takes_size {
                return Err(refused(
                    "this route's image generation does not match the tool it presents",
                ));
            }
            let _ = deferred.port.set(port);
        }
        Ok(())
    }
}

/// The route's retrieval port, set once the route is configured; the web
/// tools registered before it call through it.
struct DeferredRetrieval {
    /// The retrievals the line's wrappers ask for.
    kinds: Vec<RetrievalKind>,
    port: std::sync::OnceLock<Arc<dyn RetrievalPort>>,
}

impl RetrievalPort for DeferredRetrieval {
    fn kinds(&self) -> &[RetrievalKind] {
        &self.kinds
    }

    fn retrieve(
        &self,
        request: plakous::tools::web::RetrievalRequest,
        control: plakous::tools::OperationContext,
    ) -> plakous::tools::web::RetrievalFuture {
        match self.port.get() {
            Some(port) => port.retrieve(request, control),
            None => Box::pin(std::future::ready(Err(
                plakous::tools::web::RetrievalError::new(
                    plakous::tools::web::RetrievalErrorKind::Unavailable,
                    "the route's hosted retrieval is not configured",
                ),
            ))),
        }
    }
}

/// The route's image port, set once the route is configured; `image_gen`,
/// registered before it, reads its limits and calls through it. Whether it
/// takes a size is the route's, known before the port.
struct DeferredImage {
    takes_size: bool,
    port: std::sync::OnceLock<Arc<dyn ImageGenPort>>,
}

impl ImageGenPort for DeferredImage {
    fn max_edit_images(&self) -> usize {
        self.port.get().map_or(0, |port| port.max_edit_images())
    }

    fn takes_size(&self) -> bool {
        self.takes_size
    }

    fn generate(
        &self,
        request: ImageGenRequest,
        control: plakous::tools::OperationContext,
    ) -> ImageGenFuture {
        match self.port.get() {
            Some(port) => port.generate(request, control),
            None => Box::pin(std::future::ready(Err(
                plakous::tools::web::RetrievalError::new(
                    plakous::tools::web::RetrievalErrorKind::Unavailable,
                    "the route's image generation is not configured",
                ),
            ))),
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
