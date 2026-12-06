//! Binding the MCP servers a node's template names: definitions from the
//! frozen canonical `[mcp_servers.<id>]` tables, secret values through the
//! product's named-secret port, and one process-wide set of live clients.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use plakous::mcp::{
    McpClient, McpError, McpHttpEndpoint, McpStdioServer, McpToolPack, McpToolRecord,
    McpToolSelection,
};
use plakous::model::ToolName;
use plakous::runtime::http::NativeHttpTransport;
use plakous::tools::runner::{RunnerBackend, runner_environment};
use plakous::tools::{
    EnvironmentVariableName, ExecutionEnvironment, ExecutionEnvironmentConfig,
    ExecutionEnvironmentScope, McpServerName, ToolPack, ToolRegistration, WorkspacePolicy,
};
use serde::Deserialize;

use crate::hosted::CliFailure;
use crate::hosted::frozen_tools::McpPlacement;
use crate::hosted::tool_plan::{SelectedTool, TemplateToolSelection};

#[derive(Clone, Default)]
pub(crate) struct McpNodeServices {
    pub runner: Option<plakous::runner::RunnerServices>,
    pub product_home: Option<PathBuf>,
}
mod secret_value;
pub use secret_value::NamedSecretValue;

/// How a compile reaches the MCP servers its selection names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum McpBinding {
    /// Connect to each server, or reuse its live client: a create, open or
    /// spawn.
    Lease,
    /// Rebuild the tools from the session's frozen records with no server
    /// behind them: an exact-reopen verification, which never starts or
    /// connects to a server.
    Recorded,
}

impl McpBinding {
    /// A verification ([`TopologyHubAttach::Inspect`]) compiles from records;
    /// every other compile leases.
    ///
    /// [`TopologyHubAttach::Inspect`]: crate::hosted::topology_runtime::TopologyHubAttach::Inspect
    pub(crate) fn for_attach(attach: crate::hosted::topology_runtime::TopologyHubAttach) -> Self {
        if attach == crate::hosted::topology_runtime::TopologyHubAttach::Inspect {
            Self::Recorded
        } else {
            Self::Lease
        }
    }
}

/// The product's named secrets (`plakd secret set <name>`).
///
/// Hosting asks for a value by name at each connect and never reads the
/// secret store itself.
pub trait NamedSecrets: Send + Sync + 'static {
    /// The named secret's value, or `None` when it is not stored.
    ///
    /// # Errors
    ///
    /// Returns a one-line reason when the store refuses the read.
    fn read(&self, name: &str) -> Result<Option<NamedSecretValue>, String>;

    /// The value of this machine's runner secret `name` (`plakd runner
    /// secret set`), which only a server placed on the runner reads. `None`,
    /// the default, is a product that stores no runner secrets.
    ///
    /// # Errors
    ///
    /// Returns a one-line reason when the store refuses the read.
    fn read_runner(&self, name: &str) -> Result<Option<NamedSecretValue>, String> {
        let _ = name;
        Ok(None)
    }
}

/// A product with no named-secret store: every secret is unset.
pub(crate) struct NoNamedSecrets;

impl NamedSecrets for NoNamedSecrets {
    fn read(&self, _name: &str) -> Result<Option<NamedSecretValue>, String> {
        Ok(None)
    }
}

/// An MCP failure, keeping the missing secret's name as typed advice.
#[allow(
    clippy::needless_pass_by_value,
    reason = "error adapters consume the failing operation error, matching Result::map_err ownership"
)]
fn mcp_failure(error: McpError) -> CliFailure {
    let advice = error.secret_requirement().map(|secret| {
        plakous_host_protocol::refusal::RefusalAdvice::SecretMissing {
            server: secret.server.clone(),
            name: secret.name.clone(),
        }
    });
    CliFailure::new(error.to_string()).with_optional_advice(advice)
}

/// The node's MCP tools, frozen at bind.
pub(crate) struct BoundMcpTools {
    /// `(server, exposed name)` per selected tool.
    pub(crate) names: Vec<(McpServerName, ToolName)>,
    /// One serial-mutating registration per selected tool.
    pub(crate) registrations: Vec<ToolRegistration>,
    /// One line per tool a wildcard selection omitted.
    pub(crate) notices: Vec<String>,
    /// The frozen records, for a session record to keep.
    pub(crate) records: Vec<McpToolRecord>,
    /// Where each bound server runs.
    pub(crate) placements: BTreeMap<McpServerName, McpPlacement>,
}

impl BoundMcpTools {
    const fn empty() -> Self {
        Self {
            names: Vec::new(),
            registrations: Vec::new(),
            notices: Vec::new(),
            records: Vec::new(),
            placements: BTreeMap::new(),
        }
    }

    /// Each frozen record with the placement its server ran under.
    pub(crate) fn placed_records(&self) -> Vec<(McpToolRecord, McpPlacement)> {
        self.records
            .iter()
            .map(|record| {
                let placement = self
                    .placements
                    .get(record.server())
                    .copied()
                    .unwrap_or_default();
                (record.clone(), placement)
            })
            .collect()
    }

    fn add(
        &mut self,
        server: &McpServerName,
        pack: &McpToolPack,
        records: Vec<McpToolRecord>,
        site: &ServerSite,
    ) -> Result<(), CliFailure> {
        self.names.extend(
            pack.exposed_names()
                .into_iter()
                .map(|name| (server.clone(), name)),
        );
        self.records.extend(records);
        self.registrations.extend(
            pack.registrations()
                .map_err(|error| {
                    format!("mcp server {server} tools could not be registered: {error}")
                })?
                .into_iter()
                .map(ToolRegistration::nested_eligible),
        );
        self.placements.insert(server.clone(), site.placement());
        Ok(())
    }
}

/// Where one server's process runs: its table's `placement`, and the runner
/// this process runs its sessions on.
#[derive(Clone)]
pub(crate) enum ServerSite {
    /// Beside the agent; secrets from the host's named secrets.
    Host,
    /// Host process for a nonlocal node: fresh empty private cwd per spawn.
    HostPrivate,
    /// `placement = "runner"` with no runner selected: this machine is the
    /// node's runner, so the server runs here with secrets from its runner
    /// shelf, never the host's named secrets.
    LocalRunner,
    /// `placement = "runner"` on the selected runner: the server runs there
    /// and the runner resolves its secrets by name from its own store.
    Runner(Arc<RunnerBackend>),
}

impl ServerSite {
    fn of(placement: Option<McpPlacement>, runner: Option<Arc<RunnerBackend>>) -> Self {
        match (placement, runner) {
            (Some(McpPlacement::Runner), Some(runner)) => Self::Runner(runner),
            (Some(McpPlacement::Runner), None) => Self::LocalRunner,
            (Some(McpPlacement::Host) | None, Some(_)) => Self::HostPrivate,
            (Some(McpPlacement::Host) | None, None) => Self::Host,
        }
    }

    const fn placement(&self) -> McpPlacement {
        match self {
            Self::Host | Self::HostPrivate => McpPlacement::Host,
            Self::LocalRunner | Self::Runner(_) => McpPlacement::Runner,
        }
    }
}

/// The executor MCP connections run on: sessions bind and call from
/// executors that may end before a server should.
static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, CliFailure>> = OnceLock::new();

/// Live clients by server, definition, runner and workspace root. A client
/// lives while a bound pack holds it; dropping the last stops its process.
type ClientKey = (String, String, Option<String>, PathBuf);
static CLIENTS: OnceLock<Mutex<HashMap<ClientKey, Weak<McpClient>>>> = OnceLock::new();

fn runtime() -> Result<&'static tokio::runtime::Runtime, CliFailure> {
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("plak-mcp")
                .enable_all()
                .build()
                .map_err(|_| CliFailure::new("mcp server executor could not be started"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn clients() -> std::sync::MutexGuard<'static, HashMap<ClientKey, Weak<McpClient>>> {
    CLIENTS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Close the host's live MCP clients without starting the executor on an
/// unused host. Returns false if they did not close within `bound`.
#[doc(hidden)]
#[must_use]
pub fn shutdown_mcp_pool(bound: Duration) -> bool {
    let Some(Ok(runtime)) = RUNTIME.get() else {
        return true;
    };
    let live = clients()
        .drain()
        .filter_map(|(_, client)| client.upgrade())
        .collect::<Vec<_>>();
    runtime.block_on(async {
        let closing = live.iter().map(|client| client.close());
        tokio::time::timeout(bound, futures_util::future::join_all(closing))
            .await
            .is_ok()
    })
}

/// Connects to every server `selection` names in `workspace_root` and
/// freezes the selected tools, blocking the calling thread (bounded by each
/// server's startup budget) while the MCP executor does the work.
///
/// `tool_sections` holds the canonical tables the node's template reaches,
/// keyed `mcp_servers.<id>`. With `frozen` records the tools are rebuilt
/// from them without a listing; a tool whose live definition drifted fails
/// its first call, not the bind.
pub(crate) fn bind_mcp_tools(
    selection: &TemplateToolSelection,
    tool_sections: &BTreeMap<String, String>,
    workspace_root: &Path,
    secrets: Arc<dyn NamedSecrets>,
    frozen: Option<&[McpToolRecord]>,
    node: McpNodeServices,
) -> Result<BoundMcpTools, CliFailure> {
    if selection.mcp_servers().next().is_none() {
        return Ok(BoundMcpTools::empty());
    }
    let (selection, tool_sections, workspace_root, frozen) = (
        selection.clone(),
        tool_sections.clone(),
        workspace_root.to_path_buf(),
        frozen.map(<[McpToolRecord]>::to_vec),
    );
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    runtime()?.spawn(async move {
        let bound = bind_on_runtime(
            &selection,
            &tool_sections,
            &workspace_root,
            &secrets,
            frozen.as_deref(),
            &node,
        )
        .await;
        let _ = sender.send(bound);
    });
    receiver
        .recv()
        .map_err(|_| CliFailure::new("mcp tool binding did not finish"))?
}

async fn bind_on_runtime(
    selection: &TemplateToolSelection,
    tool_sections: &BTreeMap<String, String>,
    workspace_root: &Path,
    secrets: &Arc<dyn NamedSecrets>,
    frozen: Option<&[McpToolRecord]>,
    node: &McpNodeServices,
) -> Result<BoundMcpTools, CliFailure> {
    let mut bound = BoundMcpTools::empty();
    let runner = node
        .runner
        .as_ref()
        .map(plakous::runner::RunnerServices::backend);
    for server in selection.mcp_servers() {
        let rendered = configured_table(tool_sections, server)?;
        let definition = ServerDefinition::parse(server, rendered, runner.clone())?;
        let remedy = |failure: CliFailure| {
            CliFailure::new(format!(
                "{failure}; remedy: fix the server or remove mcp:{server} from the template's tools"
            ))
            .with_optional_advice(failure.advice().cloned())
        };
        let client = definition
            .shared_client(workspace_root, node.product_home.as_deref(), secrets)
            .await
            .map_err(remedy)?;
        let records = if let Some(frozen) = frozen {
            frozen
                .iter()
                .filter(|record| record.server() == server)
                .cloned()
                .collect::<Vec<_>>()
        } else {
            let listing = client
                .freeze(
                    definition.table.tools.as_deref(),
                    &server_selection(selection, server),
                )
                .await
                .map_err(|error| remedy(mcp_failure(error)))?;
            for notice in listing.notices() {
                tracing::warn!(%server, notice = %notice, "mcp tool omitted at bind");
            }
            bound.notices.extend(listing.notices().iter().cloned());
            listing.records().to_vec()
        };
        let pack =
            McpToolPack::new(client, records.clone()).map_err(|error| remedy(mcp_failure(error)))?;
        bound.add(server, &pack, records, &definition.site)?;
    }
    Ok(bound)
}

/// The node's MCP tools as an exact-reopen verification compiles them:
/// rebuilt from the session's frozen records with no server behind them.
/// Nothing is started or connected; the definitions and binding identities
/// are the ones a leasing reopen builds.
#[allow(
    clippy::needless_pass_by_value,
    reason = "MCP construction takes ownership of node services for the bound runtime"
)]
pub(crate) fn recorded_mcp_tools(
    selection: &TemplateToolSelection,
    tool_sections: &BTreeMap<String, String>,
    frozen: Option<&[McpToolRecord]>,
    node: McpNodeServices,
) -> Result<BoundMcpTools, CliFailure> {
    let mut bound = BoundMcpTools::empty();
    if selection.mcp_servers().next().is_none() {
        return Ok(bound);
    }
    let frozen = frozen.ok_or_else(|| {
        CliFailure::new(
            "the session's mcp tools were never frozen, so a reopen would list its servers again",
        )
    })?;
    let runner = node
        .runner
        .as_ref()
        .map(plakous::runner::RunnerServices::backend);
    for server in selection.mcp_servers() {
        let rendered = configured_table(tool_sections, server)?;
        let definition = ServerDefinition::parse(server, rendered, runner.clone())?;
        let records = frozen
            .iter()
            .filter(|record| record.server() == server)
            .cloned()
            .collect::<Vec<_>>();
        let pack = McpToolPack::unbound(server.clone(), records.clone()).map_err(|error| {
            let failure = mcp_failure(error);
            CliFailure::new(format!("mcp server {server}: {failure}"))
        })?;
        bound.add(server, &pack, records, &definition.site)?;
    }
    Ok(bound)
}

/// What one server offers a template that lists it as `mcp:<id>`, as
/// [`probe_mcp_server`] found it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct McpProbe {
    /// `(mcp name, exposed name)` per tool a session would bind.
    pub tools: Vec<(String, String)>,
    /// One line per allowed tool left out because its input schema cannot be
    /// represented.
    pub unlowerable: Vec<String>,
    /// Listed tools the server's `tools` allowlist leaves out.
    pub not_allowed: Vec<String>,
    /// Allowlist names the server does not list.
    pub not_listed: Vec<String>,
}

/// Starts or connects to one server exactly as a session bind does, on a
/// connection of its own, lists its tools, and closes it. Nothing is bound
/// and no model is called.
///
/// # Errors
///
/// Returns the one-line cause a session bind would report: an invalid table,
/// a missing secret, or a start, handshake or listing failure.
#[allow(
    clippy::needless_pass_by_value,
    reason = "MCP construction takes ownership of credential handles for the bound runtime"
)]
pub fn probe_mcp_server(
    server: &str,
    rendered: &str,
    workspace_root: &Path,
    secrets: Arc<dyn NamedSecrets>,
) -> Result<McpProbe, CliFailure> {
    let server = McpServerName::new(server.to_owned())
        .map_err(|_| CliFailure::new(format!("{server:?} is not a valid MCP server id")))?;
    let definition = ServerDefinition::parse(&server, rendered, None)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("plak-mcp-probe")
        .enable_all()
        .build()
        .map_err(|_| CliFailure::new("mcp server executor could not be started"))?;
    let (listing, listed) = runtime.block_on(async {
        let client = definition.connect(workspace_root, None, &secrets).await?;
        let outcome = async {
            let tools = client.list_tools().await?;
            let listing = plakous::mcp::FrozenMcpListing::freeze(
                &server,
                &tools,
                definition.table.tools.as_deref(),
                &McpToolSelection::All,
            )?;
            Ok::<_, McpError>((listing, tools))
        }
        .await;
        client.close().await;
        outcome.map_err(mcp_failure)
    })?;
    let listed = listed.into_iter().map(|tool| tool.name).collect::<Vec<_>>();
    let allowlist = definition.table.tools.as_ref();
    let allows = |name: &str| allowlist.is_none_or(|names| names.iter().any(|n| n == name));
    Ok(McpProbe {
        tools: listing
            .records()
            .iter()
            .map(|record| {
                (
                    record.mcp_name().to_owned(),
                    record.exposed_name().as_str().to_owned(),
                )
            })
            .collect(),
        unlowerable: listing.notices().to_vec(),
        not_allowed: listed.iter().filter(|name| !allows(name)).cloned().collect(),
        not_listed: allowlist
            .into_iter()
            .flatten()
            .filter(|name| !listed.contains(name))
            .cloned()
            .collect(),
    })
}

fn configured_table<'a>(
    tool_sections: &'a BTreeMap<String, String>,
    server: &McpServerName,
) -> Result<&'a str, CliFailure> {
    tool_sections
        .get(&format!("mcp_servers.{server}"))
        .map(String::as_str)
        .ok_or_else(|| {
            CliFailure::new(format!(
                "mcp server {server} is not configured; remedy: add [mcp_servers.{server}] \
                 to config.toml or remove mcp:{server} from the template's tools"
            ))
        })
}

fn server_selection(selection: &TemplateToolSelection, server: &McpServerName) -> McpToolSelection {
    let mut named = Vec::new();
    for entry in selection.entries() {
        match entry {
            SelectedTool::McpServer(listed) if listed == server => return McpToolSelection::All,
            SelectedTool::McpTool {
                server: listed,
                tool,
            } if listed == server => named.push(tool.clone()),
            _ => {}
        }
    }
    McpToolSelection::Named(named)
}

/// One `[mcp_servers.<id>]` table as `ToolSections` renders it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RenderedServer {
    transport: String,
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    secret_env: BTreeMap<String, String>,
    url: Option<String>,
    bearer_secret: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    secret_headers: BTreeMap<String, String>,
    tools: Option<Vec<String>>,
    placement: Option<McpPlacement>,
    startup_seconds: u64,
    call_seconds: u64,
}

#[derive(Debug, Deserialize)]
struct RenderedTables {
    mcp_servers: BTreeMap<String, RenderedServer>,
}

/// One validated frozen table and where its server runs.
pub(crate) struct ServerDefinition {
    server: McpServerName,
    rendered: String,
    pub(crate) table: RenderedServer,
    pub(crate) site: ServerSite,
}

impl ServerDefinition {
    /// Parses the one `[mcp_servers.<id>]` table of `rendered`, placed as the
    /// process places it when `runner` is its selected runner. An HTTP server
    /// cannot be placed on a runner.
    pub(crate) fn parse(
        server: &McpServerName,
        rendered: &str,
        runner: Option<Arc<RunnerBackend>>,
    ) -> Result<Self, CliFailure> {
        let invalid = || {
            CliFailure::new(format!(
                "mcp server {server} has an invalid frozen definition"
            ))
        };
        let mut tables = crate::hosted::frozen_tables::parse::<RenderedTables>(rendered)
            .ok_or_else(invalid)?;
        let table = tables
            .mcp_servers
            .remove(server.as_str())
            .filter(|_| tables.mcp_servers.is_empty())
            .ok_or_else(invalid)?;
        let site = ServerSite::of(table.placement, runner);
        let valid = match table.transport.as_str() {
            "stdio" => table.command.is_some() && table.url.is_none(),
            "http" => table.url.is_some() && site.placement() == McpPlacement::Host,
            _ => false,
        };
        if !valid {
            return Err(invalid());
        }
        Ok(Self {
            server: server.clone(),
            rendered: rendered.to_owned(),
            table,
            site,
        })
    }

    /// The live client of this definition in this workspace, connecting
    /// one when none is live.
    async fn shared_client(
        &self,
        workspace_root: &Path,
        product_home: Option<&Path>,
        secrets: &Arc<dyn NamedSecrets>,
    ) -> Result<Arc<McpClient>, CliFailure> {
        let runner = match &self.site {
            ServerSite::Runner(runner) => Some(runner.runner_id().as_str().to_owned()),
            _ => None,
        };
        let key = (
            self.server.as_str().to_owned(),
            self.rendered.clone(),
            runner,
            workspace_root.to_path_buf(),
        );
        let live = clients().get(&key).and_then(Weak::upgrade);
        if let Some(client) = live.filter(|client| !client.is_closed()) {
            return Ok(client);
        }
        let client = Arc::new(self.connect(workspace_root, product_home, secrets).await?);
        let mut clients = clients();
        clients.retain(|_, client| client.strong_count() > 0);
        clients.insert(key, Arc::downgrade(&client));
        Ok(client)
    }

    /// Starts or connects to the server, reading its secrets now from the
    /// shelf its site reads. A server on a selected runner names its secrets
    /// to the runner, so no value is read on the host.
    async fn connect(
        &self,
        workspace_root: &Path,
        product_home: Option<&Path>,
        secrets: &Arc<dyn NamedSecrets>,
    ) -> Result<McpClient, CliFailure> {
        let (server, table) = (&self.server, &self.table);
        let startup = Duration::from_secs(table.startup_seconds);
        let call = Duration::from_secs(table.call_seconds);
        let client = if let Some(url) = &table.url {
            let refused = |error: McpError| CliFailure::new(format!("mcp server {server}: {error}"));
            let mut endpoint = McpHttpEndpoint::new(url).map_err(refused)?;
            for (name, value) in &table.headers {
                endpoint = endpoint.with_header(name, value).map_err(refused)?;
            }
            for (name, secret) in &table.secret_headers {
                let value = read_secret(server, secret, secrets, Shelf::Named)?.into_header();
                endpoint = endpoint.with_secret_header(name, &value).map_err(refused)?;
            }
            if let Some(secret) = &table.bearer_secret {
                let value = read_secret(server, secret, secrets, Shelf::Named)?.into_header();
                endpoint = endpoint.with_bearer(&value).map_err(refused)?;
            }
            let transport = NativeHttpTransport::new(startup.max(call)).map_err(|error| {
                CliFailure::new(format!("mcp server {server}: {error}"))
            })?;
            McpClient::connect_http(server.clone(), endpoint, Arc::new(transport), startup).await
        } else {
            let process = self.stdio_process(secrets)?;
            let environment = service_environment(workspace_root, &self.site, product_home)?;
            McpClient::spawn_stdio(server.clone(), process, &environment, startup).await
        };
        Ok(client.map_err(mcp_failure)?.with_call_timeout(call))
    }

    fn stdio_process(&self, secrets: &Arc<dyn NamedSecrets>) -> Result<McpStdioServer, CliFailure> {
        let (server, table) = (&self.server, &self.table);
        let variable = |name: &String| {
            EnvironmentVariableName::new(name.clone()).map_err(|_| {
                CliFailure::new(format!(
                    "mcp server {server} has an invalid frozen definition"
                ))
            })
        };
        let environment = table
            .env
            .iter()
            .map(|(name, value)| Ok((variable(name)?, value.clone())))
            .collect::<Result<Vec<_>, CliFailure>>()?;
        let process = McpStdioServer::new(table.command.clone().unwrap_or_default(), table.args.clone())
            .with_environment(environment);
        if matches!(self.site, ServerSite::Runner(_)) {
            let names = table
                .secret_env
                .iter()
                .map(|(name, secret)| Ok((variable(name)?, secret.clone())))
                .collect::<Result<Vec<_>, CliFailure>>()?;
            return Ok(process.with_runner_secret_environment(names));
        }
        let values = table
            .secret_env
            .iter()
            .map(|(name, secret)| {
                let value = read_secret(server, secret, secrets, Shelf::of(&self.site))?
                    .into_environment()
                    .map_err(|reason| {
                        CliFailure::new(format!("mcp server {server}: secret {secret:?}: {reason}"))
                    })?;
                Ok((variable(name)?, value))
            })
            .collect::<Result<Vec<_>, CliFailure>>()?;
        Ok(process.with_secret_environment(values))
    }
}

/// The environment a new stdio server spawns in, on the server's site. A
/// server outlives the bind that started it, so its scope is a run of its
/// own. On a runner the workspace is named as the runner names it, and the
/// runner's own process options apply.
fn service_environment(
    workspace_root: &Path,
    site: &ServerSite,
    product_home: Option<&Path>,
) -> Result<ExecutionEnvironment, CliFailure> {
    let unavailable = || CliFailure::new("mcp server environment could not be prepared for this workspace");
    let run = plakous::model::RunId::try_from(uuid::Uuid::new_v4()).map_err(|_| unavailable())?;
    if let ServerSite::Runner(runner) = site {
        return runner_environment(
            ExecutionEnvironmentScope::Run(run),
            workspace_root,
            ".",
            ExecutionEnvironmentConfig::default(),
            Arc::clone(runner),
        )
        .map_err(|_| unavailable());
    }
    let private = matches!(site, ServerSite::HostPrivate);
    let temporary = std::env::temp_dir();
    let workspace_root = if private {
        temporary.as_path()
    } else {
        workspace_root
    };
    let workspace = WorkspacePolicy::host(workspace_root, ".").map_err(|_| unavailable())?;
    let options = crate::hosted::process_environment::options_on(
        workspace_root,
        &plakous::tools::LocalWorkspaceProbe,
    )
    .map_err(|error| CliFailure::new(error.message().to_owned()))?;
    let environment = ExecutionEnvironment::host_with_policy_and_process_options(
        ExecutionEnvironmentScope::Run(run),
        workspace,
        ExecutionEnvironmentConfig::default(),
        options,
    )
    .map_err(|_| unavailable())?;
    if !private {
        return Ok(environment);
    }
    let home = product_home
        .ok_or_else(|| CliFailure::new("nonlocal host MCP requires explicit product home"))?;
    Ok(environment.with_private_service_cwd(home.to_path_buf()))
}

/// Which of the product's secret shelves a host-side spawn reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Shelf {
    /// The host's named secrets (`plakd secret set`).
    Named,
    /// This machine's runner secrets (`plakd runner secret set`).
    Runner,
}

impl Shelf {
    const fn of(site: &ServerSite) -> Self {
        match site {
            ServerSite::Host | ServerSite::HostPrivate => Self::Named,
            ServerSite::LocalRunner | ServerSite::Runner(_) => Self::Runner,
        }
    }
}

fn read_secret(
    server: &McpServerName,
    secret: &str,
    secrets: &Arc<dyn NamedSecrets>,
    shelf: Shelf,
) -> Result<NamedSecretValue, CliFailure> {
    let (read, label, remedy) = match shelf {
        Shelf::Named => (secrets.read(secret), "secret", "supply the named secret"),
        Shelf::Runner => (
            secrets.read_runner(secret),
            "runner secret",
            "supply the runner secret",
        ),
    };
    match read {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err(CliFailure::new(format!(
            "mcp server {server}: {label} {secret:?} is not set; {remedy}"
        ))
        .with_advice(
            plakous_host_protocol::refusal::RefusalAdvice::SecretMissing {
                server: server.to_string(),
                name: secret.to_owned(),
            },
        )),
        Err(reason) => Err(CliFailure::new(format!("mcp server {server}: {reason}"))),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod runner_tests;
