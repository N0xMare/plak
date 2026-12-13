//! Line tools: Streamable HTTP MCP servers called over Fetch and the
//! external agent tools, each enabled per settings template, and the retired
//! `code_js` and `code_py` cells of a line whose session froze them. The settings document's `line_tools` table configures
//! them; a home whose settings have none falls back to the deployment's
//! `LINE_TOOLS` document of the same shape:
//!
//! ```json
//! { "templates": { "root": { "external_agents": true, "mcp": ["lebop"] } },
//!   "mcp": { "lebop": { "url": "https://lebop.example/mcp", "binding": "LEBOP",
//!     "bearer_secret": "LEBOP_TOKEN", "headers": { "X-Lebop-Workspace": "ws-1" },
//!     "tools": ["search"] } } }
//! ```
//!
//! `binding` names a service binding; without one the object fetches the URL.
//! `bearer_secret` names a deployment secret; `tools` is an allowlist.
//! Neither may name one of the platform's own bindings, secrets or variables.
//! Secret values stay in the deployment, never in settings.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use plakd_core::hosted::line_settings::DEPLOYMENT_NAMES;
use plakd_wire_types::hosted_settings::{HostedLineTools, HostedTemplateTools};
use plakous::codemode::NestedCallObserver;
use plakous::mcp::{McpClient, McpHttpEndpoint, McpToolPack, McpToolSelection};
use plakous::model::Clock;
use plakous::tools::{McpServerName, ToolPack as _, ToolPolicy, ToolRegistryBuilder};
use wasm_bindgen::prelude::*;

use plakd_core::hosted::cloud::line::cell_heap::{self, CellHeap};

use crate::codemode::{self, CellJournal, NestedTool};
use crate::gateway::McpFetchTransport;

/// Bound on connecting to a server and its `initialize`.
const STARTUP: Duration = Duration::from_secs(15);
/// Bound on each later request, a listing or a tool call.
const CALL: Duration = Duration::from_secs(30);

/// Why a line tools document did not resolve.
#[derive(Debug)]
pub(crate) enum Unresolved {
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
}

/// One activation's line tools: the deployment's `LINE_TOOLS`, read once,
/// and the deployment environment a settings document's secrets resolve
/// from. A `LINE_TOOLS` document that names a missing server or secret
/// refuses the activation.
#[wasm_bindgen]
pub struct LineTools {
    env: JsValue,
    root_external_agents: bool,
    external_agent_default_mode: Option<String>,
    templates: BTreeMap<String, HostedTemplateTools>,
    servers: BTreeMap<String, Arc<Server>>,
    heap: CellHeap,
}

/// The deployment's own `CODE_MODE_HEAP_MIB`, never a settings document's:
/// unset or `null` (as workerd binds an unset `fromEnvironment` variable) is
/// the defaults; any other binding that is not text is refused.
fn deployment_heap(env: &JsValue) -> Result<CellHeap, String> {
    let value = js_sys::Reflect::get(env, &JsValue::from_str(cell_heap::VARIABLE))
        .unwrap_or(JsValue::UNDEFINED);
    if value.is_undefined() || value.is_null() {
        return Ok(CellHeap::default());
    }
    let document = value.as_string().ok_or_else(|| {
        format!(
            "{} must be a text variable holding JSON",
            cell_heap::VARIABLE
        )
    })?;
    CellHeap::parse(&document)
}

#[wasm_bindgen]
impl LineTools {
    /// Reads `document`, resolving each server's bearer secret from `env`.
    /// An empty document enables nothing.
    #[wasm_bindgen(constructor)]
    pub fn new(document: &str, env: &JsValue) -> Result<LineTools, JsError> {
        let invalid = |reason: String| JsError::new(&format!("LINE_TOOLS: {reason}"));
        let document = if document.trim().is_empty() {
            HostedLineTools::default()
        } else {
            serde_json::from_str(document).map_err(|error| invalid(error.to_string()))?
        };
        let heap = deployment_heap(env).map_err(|reason| JsError::new(&reason))?;
        Self::resolve(document, env.clone(), heap).map_err(|reason| invalid(reason.to_string()))
    }
}

impl LineTools {
    /// The tools a line configured under `settings_tools` runs with: those,
    /// resolved against this activation's environment, or this activation's
    /// `LINE_TOOLS` when the settings carry none.
    ///
    /// # Errors
    /// Names a server or secret the settings tools cannot resolve.
    pub(crate) fn for_settings(
        &self,
        settings_tools: Option<&HostedLineTools>,
    ) -> Result<Option<Self>, Unresolved> {
        settings_tools
            .map(|document| {
                Self::resolve(document.clone(), self.env.clone(), self.heap).map_err(|reason| {
                    match reason {
                        Unresolved::Invalid(reason) => {
                            Unresolved::Invalid(format!("settings line_tools: {reason}"))
                        }
                        Unresolved::MissingSecret(reason) => {
                            Unresolved::MissingSecret(format!("settings line_tools: {reason}"))
                        }
                    }
                })
            })
            .transpose()
    }

    fn resolve(
        document: HostedLineTools,
        env: JsValue,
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
                let token = js_sys::Reflect::get(&env, &JsValue::from_str(secret))
                    .ok()
                    .and_then(|value| value.as_string())
                    .filter(|token| !token.is_empty())
                    .ok_or_else(|| {
                        Unresolved::MissingSecret(format!("secret {secret} is not configured"))
                    })?;
                endpoint = endpoint.with_bearer(&token).map_err(|e| invalid(&e))?;
            }
            let server = Server {
                name: McpServerName::new(&name).map_err(|e| invalid(&e))?,
                endpoint,
                binding: server.binding,
                allowlist: server.tools,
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
        let external_agent_default_mode = document
            .external_agent_default_mode
            .map(|mode| mode.trim().to_owned())
            .filter(|mode| !mode.is_empty());
        Ok(Self {
            env,
            root_external_agents: document.root_external_agents,
            external_agent_default_mode,
            templates: document.templates,
            servers,
            heap,
        })
    }

    /// The deployment's heap bounds of Code Mode cells.
    pub(crate) const fn cell_heap(&self) -> CellHeap {
        self.heap
    }

    /// Whether `template` offers the external agent tools, which spend the
    /// gateway's Amp account; off unless `root_external_agents` or the
    /// template opts in.
    pub(crate) fn external_agents(&self, template: Option<&str>) -> bool {
        let override_flag = template
            .and_then(|template| self.templates.get(template))
            .and_then(|tools| tools.external_agents);
        override_flag.unwrap_or(self.root_external_agents)
    }

    /// Optional default `agent_mode` for `external_agent_spawn`.
    pub(crate) fn external_agent_default_mode(&self) -> Option<&str> {
        self.external_agent_default_mode.as_deref()
    }

    /// Connects to the MCP servers `template` enables and registers their
    /// frozen tools, then, for a line whose session froze them
    /// (`code_cells`), the retired `code_js` and `code_py` cells, whose
    /// nested calls reach those tools. A server that does not answer fails
    /// the configuration; a retry may succeed.
    /// `nested` holds the line's other tools a cell may call, each call
    /// admitted under `policy` as the line's direct call of it is and told to
    /// `observer`. Returns
    /// `nested` with the MCP tools added, unless the cells took them.
    #[allow(
        clippy::too_many_arguments,
        reason = "each input is one distinct fact of the line's tools"
    )]
    pub(crate) async fn register(
        &self,
        template: Option<&str>,
        code_cells: bool,
        mut nested: Vec<NestedTool>,
        journal: impl FnOnce() -> Result<CellJournal, Box<dyn std::error::Error>>,
        clock: &Arc<dyn Clock>,
        policy: &Arc<dyn ToolPolicy>,
        observer: &Arc<dyn NestedCallObserver>,
        tools: &mut ToolRegistryBuilder,
    ) -> Result<Vec<NestedTool>, Box<dyn std::error::Error>> {
        let servers = template
            .and_then(|template| self.templates.get(template))
            .map_or(&[][..], |enabled| enabled.mcp.as_slice());
        for name in servers {
            let server = self
                .servers
                .get(name)
                .ok_or_else(|| format!("mcp server {name} is not configured"))?;
            let client = Arc::new(
                McpClient::connect_http(
                    server.name.clone(),
                    server.endpoint.clone(),
                    Arc::new(McpFetchTransport {
                        binding: server.binding.clone(),
                    }),
                    STARTUP,
                )
                .await?
                .with_call_timeout(CALL),
            );
            let listing = client
                .freeze(server.allowlist.as_deref(), &McpToolSelection::All)
                .await?;
            for record in listing.records() {
                nested.push(NestedTool::mcp(&client, record)?);
            }
            let pack = McpToolPack::new(client, listing.records().to_vec())?;
            // Code Mode nests them; the line's menu presents nested-eligible tools.
            for registration in pack.registrations()? {
                tools.register(registration.nested_eligible())?;
            }
        }
        if code_cells {
            for registration in
                codemode::registrations(&journal()?, clock, nested, policy, observer)?
            {
                tools.register(registration)?;
            }
            return Ok(Vec::new());
        }
        Ok(nested)
    }
}
