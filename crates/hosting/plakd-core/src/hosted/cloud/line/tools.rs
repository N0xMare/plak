//! Line tools: Streamable HTTP MCP servers and tool exposure,
//! each enabled per settings template. The settings
//! document's `line_tools` table configures them; a home whose settings have none falls back to the deployment's
//! `LINE_TOOLS` document of the same shape:
//!
//! ```json
//! { "templates": { "root": { "mcp": ["lebop"] } },
//!   "mcp": { "lebop": { "url": "https://lebop.example/mcp", "binding": "LEBOP",
//!     "bearer_secret": "LEBOP_TOKEN", "headers": { "X-Lebop-Workspace": "ws-1" },
//!     "tools": ["search"] } } }
//! ```
//!
//! `binding` names a service binding; without one the object fetches the URL.
//! `bearer_secret` names a deployment secret; `tools` is an allowlist. The
//! host resolves both: [`McpFetch`] opens a binding and [`Secrets`] reads a
//! secret.
//! Neither may name one of the platform's own bindings, secrets or variables.
//! Secret values stay in the deployment, never in settings.
//!
//! Each server's tools are deferred unless the server or the template sets
//! its `exposure` to `eager` (spec 01 §8.5). A line builds a server's tools
//! from the listing Home keeps for its definition without contacting it,
//! and refreshes a stale one in the background; a server Home has no
//! listing for is listed live, every such server at once. A server that
//! cannot be listed is recorded degraded and left out; it never holds up
//! the line or the other servers.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{LocalBoxFuture, join_all};
use plakd_wire_types::hosted_settings::{
    HostedLineTools, HostedMcpServer, HostedTemplateTools, HostedToolExposure,
};
use plakous::gateway::{GatewayCustody, GatewayHttpTransport, mcp_account, mcp_pin_binding};
use plakous::mcp::MAX_RESPONSE_BYTES;
use plakous::mcp::{
    FrozenMcpListing, McpClient, McpError, McpErrorKind, McpHttpEndpoint, McpTool, McpToolPack,
    McpToolSelection,
};
use plakous::runtime::HttpTransport;
use plakous::tools::deferred::ToolExposure;
use plakous::tools::{DeferredTool, McpServerName, ToolPack as _};
use serde_json::Value;

use super::cell_heap::CellHeap;
use super::codemode::NestedTool;
use super::composition;
use crate::hosted::cloud::home::{McpListingEntry, McpListingReport};
use crate::hosted::line_settings::{DEPLOYMENT_NAMES, admit_exposure, admit_gateway};
use crate::hosted::sessions::digest_parts;

/// Bound on connecting to a server and its `initialize`.
const STARTUP: Duration = Duration::from_secs(15);
/// Bound on each later request, a listing or a tool call.
const CALL: Duration = Duration::from_secs(30);
/// Bound on one relayed request's body.
const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;

/// Why a line tools document did not resolve.
#[derive(Debug)]
pub enum Unresolved {
    /// A definition no retry can change.
    Invalid(String),
    /// A deployment secret not configured yet, which the operator may set.
    MissingSecret(String),
}

impl std::fmt::Display for Unresolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(reason) | Self::MissingSecret(reason) => f.write_str(reason),
        }
    }
}

struct Server {
    name: McpServerName,
    endpoint: McpHttpEndpoint,
    binding: String,
    allowlist: Option<Vec<String>>,
    exposure: HostedToolExposure,
    /// Whether the credential gateway holds the bearer, under the server's
    /// `mcp-<id>` account, and relays every request to its one URL.
    gateway: bool,
    /// Home's key of the server's listing: its id and a digest of its
    /// definition, which names secrets and never holds their values.
    key: String,
}

/// How one server's requests leave the line.
pub type Transport = Arc<dyn HttpTransport + Send + Sync>;

/// The host's transport to a server that the gateway does not relay: over
/// the deployment's service binding of the name given, or the host's own
/// fetch when the name is empty.
pub type McpFetch<'a> = dyn Fn(&str) -> Transport + 'a;

/// The host's deployment secret of the name given, if it holds one.
pub type Secrets<'a> = dyn Fn(&str) -> Option<String> + 'a;

impl Server {
    /// A client that connects at its first call.
    fn lazy(&self, transport: &Transport) -> McpClient {
        McpClient::lazy_http(
            self.name.clone(),
            self.endpoint.clone(),
            Arc::clone(transport),
            STARTUP,
        )
        .with_call_timeout(CALL)
    }

    /// Connects and lists the server's tools.
    async fn list(&self, transport: &Transport) -> Result<(McpClient, Vec<McpTool>), McpError> {
        let client = McpClient::connect_http(
            self.name.clone(),
            self.endpoint.clone(),
            Arc::clone(transport),
            STARTUP,
        )
        .await?
        .with_call_timeout(CALL);
        let tools = client.list_tools().await;
        match tools {
            Ok(tools) => Ok((client, tools)),
            Err(error) => {
                client.close().await;
                Err(error)
            }
        }
    }

    /// The server's transport: the gateway's relay of its `mcp-<id>`
    /// account, pinned to its URL, or the host's over its binding.
    fn transport(
        &self,
        gateway: &GatewayCustody,
        fetch: &McpFetch<'_>,
    ) -> Result<Transport, String> {
        if !self.gateway {
            return Ok(fetch(&self.binding));
        }
        let url = self.endpoint.url();
        let path = url
            .find("://")
            .and_then(|scheme| url[scheme + 3..].find('/').map(|at| scheme + 3 + at))
            .unwrap_or(url.len());
        let relay = GatewayHttpTransport::new(
            gateway,
            &mcp_account(self.name.as_str()),
            &url[..path],
            MAX_REQUEST_BYTES,
            MAX_RESPONSE_BYTES,
        )
        .map_err(|error| format!("mcp server {}: {error}", self.name))?
        .pinned_to(&mcp_pin_binding(url))
        .with_remedy(&format!(
            "add [mcp.{}] with this url to gateway.toml and run `plak-gateway key set {}`",
            self.name,
            mcp_account(self.name.as_str())
        ));
        Ok(Arc::new(relay))
    }
}

/// Home's record of its lines' MCP listings.
pub trait ListingHome {
    /// The listing and health Home keeps under `key`; `None` on a miss or
    /// a failed read.
    fn read<'a>(&'a self, key: &'a str) -> LocalBoxFuture<'a, Option<McpListingEntry>>;
    /// Offers Home a listing or a failure under `key`, best effort.
    fn record(&self, key: &str, report: &McpListingReport);
    /// Reports a degraded server to the operator.
    fn degraded(&self, message: &str);
}

/// Runs work after the configure returns, best effort.
pub type Background<'a> = dyn Fn(LocalBoxFuture<'static, ()>) + 'a;

/// One enabled MCP tool: a deferred candidate and the nested tool a cell
/// calls it by when it is presented eagerly.
pub struct McpCandidate {
    /// The tool under its server's deferred namespace.
    pub tool: DeferredTool,
    /// The tool a cell calls by its own name.
    pub nested: NestedTool,
}

/// One activation's line tools: the deployment's `LINE_TOOLS`, read once.
/// A `LINE_TOOLS` document that names a missing server or secret refuses
/// the activation.
pub struct LineTools {
    templates: BTreeMap<String, HostedTemplateTools>,
    servers: BTreeMap<String, Arc<Server>>,
    heap: CellHeap,
}

impl LineTools {
    /// Parses a deployment `LINE_TOOLS` JSON document (an empty document
    /// enables nothing), resolving each server's bearer secret from `secrets`
    /// with the deployment's cell `heap`.
    ///
    /// # Errors
    /// Prefixes any JSON or resolution error with `LINE_TOOLS: `.
    pub fn parse_deployment(
        document: &str,
        secrets: &Secrets<'_>,
        heap: CellHeap,
    ) -> Result<Self, String> {
        let invalid = |reason: &dyn std::fmt::Display| format!("LINE_TOOLS: {reason}");
        let document = if document.trim().is_empty() {
            HostedLineTools::default()
        } else {
            serde_json::from_str(document).map_err(|error| invalid(&error))?
        };
        Self::resolve(document, secrets, heap).map_err(|reason| invalid(&reason))
    }

    /// The tools a line configured under `settings_tools` runs with: those,
    /// resolved against the deployment's `secrets`, or this activation's
    /// `LINE_TOOLS` when the settings carry none.
    ///
    /// # Errors
    /// Names a server or secret the settings tools cannot resolve.
    pub fn for_settings(
        &self,
        settings_tools: Option<&HostedLineTools>,
        secrets: &Secrets<'_>,
    ) -> Result<Option<Self>, Unresolved> {
        settings_tools
            .map(|document| {
                Self::resolve(document.clone(), secrets, self.heap).map_err(|reason| match reason {
                    Unresolved::Invalid(reason) => {
                        Unresolved::Invalid(format!("settings line_tools: {reason}"))
                    }
                    Unresolved::MissingSecret(reason) => {
                        Unresolved::MissingSecret(format!("settings line_tools: {reason}"))
                    }
                })
            })
            .transpose()
    }

    /// The deployment's `document`, each server's bearer read from
    /// `secrets`, with the deployment's cell `heap`. An empty document
    /// enables nothing.
    ///
    /// # Errors
    /// Names a definition no retry can change, or a secret not configured.
    pub fn resolve(
        document: HostedLineTools,
        secrets: &Secrets<'_>,
        heap: CellHeap,
    ) -> Result<Self, Unresolved> {
        let invalid = |reason: &dyn std::fmt::Display| Unresolved::Invalid(reason.to_string());
        let mut servers = BTreeMap::new();
        for (name, server) in document.mcp {
            if let Some(reserved) = [Some(&server.binding), server.bearer_secret.as_ref()]
                .into_iter()
                .flatten()
                .find(|named| DEPLOYMENT_NAMES.contains(&named.as_str()))
            {
                return Err(Unresolved::Invalid(format!(
                    "mcp server {name} names the platform's {reserved}"
                )));
            }
            let mut endpoint = McpHttpEndpoint::new(&server.url).map_err(|e| invalid(&e))?;
            for (header, value) in &server.headers {
                endpoint = endpoint
                    .with_header(header, value)
                    .map_err(|e| invalid(&e))?;
            }
            if let Some(secret) = &server.bearer_secret {
                let token = secrets(secret)
                    .filter(|token| !token.is_empty())
                    .ok_or_else(|| {
                        Unresolved::MissingSecret(format!("secret {secret} is not configured"))
                    })?;
                endpoint = endpoint.with_bearer(&token).map_err(|e| invalid(&e))?;
            }
            admit_gateway(&name, &server).map_err(Unresolved::Invalid)?;
            let key = listing_key(&name, &server)?;
            let server = Server {
                name: McpServerName::new(&name).map_err(|e| invalid(&e))?,
                endpoint,
                binding: server.binding,
                allowlist: server.tools,
                exposure: server.exposure,
                gateway: server.gateway,
                key,
            };
            servers.insert(name, Arc::new(server));
        }
        if let Some(missing) = document
            .templates
            .values()
            .flat_map(|tools| &tools.mcp)
            .find(|server| !servers.contains_key(*server))
        {
            return Err(Unresolved::Invalid(format!(
                "mcp server {missing} is not configured"
            )));
        }
        for (name, enabled) in &document.templates {
            admit_exposure(name, enabled).map_err(Unresolved::Invalid)?;
        }
        Ok(Self {
            templates: document.templates,
            servers,
            heap,
        })
    }

    /// The deployment's heap bounds of Code Mode cells.
    pub const fn cell_heap(&self) -> CellHeap {
        self.heap
    }

    /// How `template`'s lines present each deferred namespace: each enabled
    /// server's own exposure, then the template's, over the default
    /// deferred.
    pub fn exposure(&self, template: Option<&str>) -> BTreeMap<String, ToolExposure> {
        let Some(enabled) = template.and_then(|template| self.templates.get(template)) else {
            return BTreeMap::new();
        };
        let mut exposure = BTreeMap::new();
        for name in &enabled.mcp {
            if let Some(server) = self.servers.get(name) {
                exposure.insert(
                    plakous::tools::deferred::mcp_namespace(name),
                    server.exposure,
                );
            }
        }
        exposure.extend(enabled.exposure.clone());
        exposure
            .into_iter()
            .map(|(namespace, exposure)| {
                let exposure = match exposure {
                    HostedToolExposure::Deferred => ToolExposure::Deferred,
                    HostedToolExposure::Eager => ToolExposure::Eager,
                };
                (namespace, exposure)
            })
            .collect()
    }

    /// The tools of the MCP servers `template` enables, plus the exact
    /// per-server listings bound for the line.
    ///
    /// When `pinned` is `Some` (reopening a created line that pinned its MCP
    /// listings), rebuilds each pinned server lazily from its pinned listing
    /// with zero Home or upstream reads, preventing binding drift on server
    /// outages or Home cache clears.
    ///
    /// When `pinned` is `None`: uses Home's cache or lists live. On a new
    /// line (`!existing_line`), unreachable servers degrade gracefully (with
    /// a 60 s negative cache); on a pre-pin existing line (`existing_line`),
    /// an unreachable server with no kept listing fails transiently so reopen
    /// retries instead of refusing the line on a binding mismatch.
    ///
    /// # Errors
    /// Refuses a server definition no request can fix, a transient transport
    /// or listing failure on an existing line, or a listing whose tools do
    /// not freeze.
    pub async fn mcp_tools(
        &self,
        template: Option<&str>,
        existing_line: bool,
        pinned: Option<&BTreeMap<String, Value>>,
        gateway: &GatewayCustody,
        fetch: &McpFetch<'_>,
        home: &Rc<dyn ListingHome>,
        background: &Background<'_>,
    ) -> Result<(Vec<McpCandidate>, BTreeMap<String, Value>), Box<dyn std::error::Error>> {
        if existing_line && let Some(pinned) = pinned {
            let mut candidates = Vec::new();
            for (name, listing_value) in pinned {
                let server = self
                    .servers
                    .get(name)
                    .ok_or_else(|| format!("mcp server {name} is not configured"))?;
                let transport = server
                    .transport(gateway, fetch)
                    .map_err(Box::<dyn std::error::Error>::from)?;
                let tools: Vec<McpTool> = serde_json::from_value(listing_value.clone())?;
                let client = Arc::new(server.lazy(&transport));
                append_candidates(server, &client, &tools, &mut candidates)?;
            }
            return Ok((candidates, pinned.clone()));
        }
        let servers = template
            .and_then(|template| self.templates.get(template))
            .map_or(&[][..], |enabled| enabled.mcp.as_slice())
            .iter()
            .map(|name| {
                self.servers
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("mcp server {name} is not configured"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut candidates = Vec::new();
        let mut bound = BTreeMap::new();
        let mut active = Vec::with_capacity(servers.len());
        for server in servers {
            if let Some(listing_value) = pinned.and_then(|map| map.get(server.name.as_str())) {
                // Seeded build-upgrade successor line: reuse the source line's
                // pinned listing for servers still enabled on this template so
                // a transient MCP outage during upgrade never drops tools.
                let transport = match server.transport(gateway, fetch) {
                    Ok(transport) => transport,
                    Err(error) => {
                        home.degraded(&format!("mcp server {} is degraded: {error}", server.name));
                        home.record(&server.key, &McpListingReport::Failed { failure: error });
                        continue;
                    }
                };
                let mut tools: Vec<McpTool> = serde_json::from_value(listing_value.clone())?;
                if let Some(allowlist) = &server.allowlist {
                    tools.retain(|tool| allowlist.contains(&tool.name));
                }
                let client = Arc::new(server.lazy(&transport));
                let mut listed = Vec::new();
                let pinned_ok = append_candidates(&server, &client, &tools, &mut listed)
                    .map_err(|error| error.to_string())
                    .and_then(|()| {
                        let listing =
                            serde_json::to_value(&tools).map_err(|error| error.to_string())?;
                        composition::pin_listing(&mut bound, server.name.as_str(), listing)
                    });
                match pinned_ok {
                    Ok(()) => candidates.append(&mut listed),
                    Err(error) => {
                        home.degraded(&format!("mcp server {} is degraded: {error}", server.name));
                    }
                }
                continue;
            }
            match server.transport(gateway, fetch) {
                Ok(transport) => active.push((server, transport)),
                Err(error) if existing_line => return Err(error.into()),
                Err(error) => {
                    home.degraded(&format!("mcp server {} is degraded: {error}", server.name));
                    home.record(&server.key, &McpListingReport::Failed { failure: error });
                }
            }
        }
        let listed = join_all(active.iter().map(|(server, transport)| {
            listed_tools(server, transport, existing_line, home, background)
        }))
        .await;
        for ((server, _), listed) in active.iter().zip(listed) {
            let Some((client, mut tools)) = listed? else {
                continue;
            };
            // The line pins only the tools it may call.
            if let Some(allowlist) = &server.allowlist {
                tools.retain(|tool| allowlist.contains(&tool.name));
            }
            let client = Arc::new(client);
            // A listing that does not freeze, such as two tools exposed
            // under one name, will not freeze on a retry either: a new line
            // leaves its server out degraded.
            let mut listed = Vec::new();
            let pinned = append_candidates(server, &client, &tools, &mut listed)
                .map_err(|error| error.to_string())
                .and_then(|()| {
                    let listing =
                        serde_json::to_value(&tools).map_err(|error| error.to_string())?;
                    composition::pin_listing(&mut bound, server.name.as_str(), listing)
                });
            match pinned {
                Ok(()) => candidates.append(&mut listed),
                Err(error) if existing_line => return Err(error.into()),
                Err(error) => {
                    home.degraded(&format!("mcp server {} is degraded: {error}", server.name));
                }
            }
        }
        Ok((candidates, bound))
    }
}

fn append_candidates(
    server: &Server,
    client: &Arc<McpClient>,
    tools: &[McpTool],
    candidates: &mut Vec<McpCandidate>,
) -> Result<(), Box<dyn std::error::Error>> {
    let listing = FrozenMcpListing::freeze(
        &server.name,
        tools,
        server.allowlist.as_deref(),
        &McpToolSelection::All,
    )?;
    let namespace = plakous::tools::deferred::mcp_namespace(server.name.as_str());
    let pack = McpToolPack::new(Arc::clone(client), listing.records().to_vec())?;
    for (record, registration) in listing.records().iter().zip(pack.registrations()?) {
        candidates.push(McpCandidate {
            // A Direct line's menu presents nested-eligible tools.
            tool: DeferredTool::new(namespace.clone(), registration.nested_eligible()),
            nested: NestedTool::mcp(client, record)?,
        });
    }
    Ok(())
}

/// Home's key of one server's listing.
fn listing_key(name: &str, server: &HostedMcpServer) -> Result<String, Unresolved> {
    // How lines present the tools is not what the server lists: toggling
    // `exposure` keeps the cached listing.
    let listed = HostedMcpServer {
        exposure: HostedToolExposure::default(),
        ..server.clone()
    };
    let definition = serde_json::to_string(&listed)
        .map_err(|error| Unresolved::Invalid(format!("mcp server {name}: {error}")))?;
    let digest = digest_parts(&["plak.mcp-listing.v1", name, &definition]);
    Ok(format!("{name}:{}", &digest[..32]))
}

/// One server's client and listed tools: the listing Home keeps, behind a
/// client that connects at its first call, else a live listing. On a new
/// line (`!existing_line`), returns `None` for a server that could not be
/// listed (or failed within the negative-cache window); on an existing line
/// (`existing_line`), returns the transient error so reopen retries instead
/// of silently changing the line's bound tool surface.
async fn listed_tools(
    server: &Arc<Server>,
    transport: &Transport,
    existing_line: bool,
    home: &Rc<dyn ListingHome>,
    background: &Background<'_>,
) -> Result<Option<(McpClient, Vec<McpTool>)>, McpError> {
    let entry = home.read(&server.key).await;
    let fresh = entry.as_ref().is_some_and(|entry| entry.fresh);
    let failure_fresh = entry.as_ref().is_some_and(|entry| entry.failure_fresh);
    let kept = entry
        .and_then(|entry| entry.listing)
        .and_then(|listing| serde_json::from_value::<Vec<McpTool>>(listing).ok());
    if let Some(tools) = kept {
        if !fresh && !failure_fresh {
            let (server, home) = (Arc::clone(server), Rc::clone(home));
            let transport = Arc::clone(transport);
            background(Box::pin(async move {
                let outcome = server.list(&transport).await;
                if let Some((client, _)) = record(&server, &home, outcome) {
                    client.close().await;
                }
            }));
        }
        return Ok(Some((server.lazy(transport), tools)));
    }
    if !existing_line && failure_fresh {
        return Ok(None);
    }
    match server.list(transport).await {
        Err(error) if error.kind() == McpErrorKind::Definition => Err(error),
        Err(error) if existing_line => {
            record_failure(server, home, &error);
            Err(error)
        }
        outcome => Ok(record(server, home, outcome)),
    }
}

/// Records a failed listing probe with Home.
fn record_failure(server: &Server, home: &Rc<dyn ListingHome>, error: &McpError) {
    let failure = error.to_string();
    home.degraded(&format!(
        "mcp server {} is degraded: {failure}",
        server.name
    ));
    home.record(&server.key, &McpListingReport::Failed { failure });
}

/// Records a live listing, or why there is none, with Home.
fn record(
    server: &Server,
    home: &Rc<dyn ListingHome>,
    outcome: Result<(McpClient, Vec<McpTool>), McpError>,
) -> Option<(McpClient, Vec<McpTool>)> {
    match outcome {
        Ok((client, tools)) => {
            if let Ok(listing) = serde_json::to_value(&tools) {
                home.record(&server.key, &McpListingReport::Listed { listing });
            }
            Some((client, tools))
        }
        Err(error) => {
            record_failure(server, home, &error);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_deployment_handles_empty_and_prefixes_errors() {
        let none = |_: &str| None;
        let tools = LineTools::parse_deployment("  ", &none, CellHeap::default()).unwrap();
        assert!(tools.exposure(None).is_empty());

        let err = LineTools::parse_deployment("{bad", &none, CellHeap::default())
            .err()
            .unwrap();
        assert!(err.starts_with("LINE_TOOLS: "), "{err}");

        let err = LineTools::parse_deployment(
            r#"{"templates":{"root":{"mcp":["missing"]}}}"#,
            &none,
            CellHeap::default(),
        )
        .err()
        .unwrap();
        assert!(
            err.starts_with("LINE_TOOLS: ") && err.contains("missing"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn seeded_line_reuses_pinned_mcp_without_live_listing_and_drops_removed_servers() {
        struct NoopHome;
        impl ListingHome for NoopHome {
            fn read<'a>(&'a self, _: &'a str) -> LocalBoxFuture<'a, Option<McpListingEntry>> {
                Box::pin(async { None })
            }
            fn record(&self, _: &str, _: &McpListingReport) {}
            fn degraded(&self, _: &str) {}
        }

        let none = |_: &str| None;
        let tools = LineTools::parse_deployment(
            r#"{
                "mcp": {
                    "lebop": { "url": "https://mcp.example.test/mcp" }
                },
                "templates": {
                    "root": { "mcp": ["lebop"] }
                }
            }"#,
            &none,
            CellHeap::default(),
        )
        .unwrap();

        let gateway = GatewayCustody::with_http_transport(
            Arc::new(NoopTransport),
            plakous::gateway::SensitiveBytes::new(b"plakgw1.test.key".to_vec()),
            |_| None,
        )
        .unwrap();
        let fetch = |_: &str| -> Transport { Arc::new(PanicMcpTransport) };
        let home: Rc<dyn ListingHome> = Rc::new(NoopHome);
        let spawn = |_: LocalBoxFuture<'static, ()>| {};

        let mut pinned = BTreeMap::new();
        pinned.insert(
            "lebop".to_owned(),
            serde_json::json!([{
                "name": "search",
                "description": "Search docs",
                "inputSchema": { "type": "object", "properties": {} }
            }]),
        );
        pinned.insert(
            "removed_srv".to_owned(),
            serde_json::json!([{
                "name": "stale",
                "description": "Removed server tool",
                "inputSchema": { "type": "object", "properties": {} }
            }]),
        );

        let (candidates, bound) = tools
            .mcp_tools(
                Some("root"),
                false,
                Some(&pinned),
                &gateway,
                &fetch,
                &home,
                &spawn,
            )
            .await
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].tool.registration().name().as_str(),
            "mcp__lebop__search"
        );
        assert!(bound.contains_key("lebop"));
        assert!(
            !bound.contains_key("removed_srv"),
            "removed MCP server must not be retained in bound pins: {bound:?}"
        );
    }

    struct NoopTransport;
    impl HttpTransport for NoopTransport {
        fn send(&self, _: plakous::runtime::HttpRequest) -> plakous::runtime::HttpResponseFuture {
            panic!("gateway transport must not be called for pinned MCP server without auth")
        }
    }

    struct PanicMcpTransport;
    impl HttpTransport for PanicMcpTransport {
        fn send(&self, _: plakous::runtime::HttpRequest) -> plakous::runtime::HttpResponseFuture {
            panic!("live MCP HTTP listing must not run when adopted pinned_mcp covers server")
        }
    }
}
