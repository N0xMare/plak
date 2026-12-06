//! The optional tools a template names, and the deterministic plan they
//! resolve to at session bind.
//!
//! A template's `tools` list is parsed once into a [`TemplateToolSelection`].
//! Hosted binding checks the exact gateway route's capabilities. Native
//! binding also resolves the MCP listings and builds the execution ports.
//! Both emit the optional tools in the same deterministic order.

use std::collections::BTreeSet;
use std::fmt;

use plakous::model::HostedRetrievalTool;
use plakous::tools::McpServerName;

#[cfg(not(target_arch = "wasm32"))]
use plakous::tools::web::WebTool;
#[cfg(not(target_arch = "wasm32"))]
mod native;
mod route;
#[cfg(not(target_arch = "wasm32"))]
pub use native::NodeToolSelection;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::{
    DeferredImagePort, DeferredRetrievalPort, PlannedTool, ToolPlan, ToolRoute, bind_tool_plan,
    check_retrieval_options,
};
pub(crate) use route::unsupported_web_search_option;

/// Maximum byte length of the MCP tool part of `mcp:<id>/<tool>`.
pub const MAX_MCP_TOOL_NAME_BYTES: usize = 128;

/// The closed set of optional tools a template enables by name.
///
/// Declaration order is plan order: the hosted-retrieval wrappers
/// `web_search, web_fetch, x_search`, then the Plak-run tools
/// `fetch_url, image_gen`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum OptionalTool {
    /// Hosted web search through the route's provider.
    WebSearch,
    /// Hosted page fetch through the route's provider.
    WebFetch,
    /// Hosted X search through the route's provider.
    XSearch,
    /// Plak-run HTTP fetch.
    FetchUrl,
    /// Plak-run image generation.
    ImageGen,
}

impl OptionalTool {
    /// Every optional tool, in plan order.
    pub const ALL: [Self; 5] = [
        Self::WebSearch,
        Self::WebFetch,
        Self::XSearch,
        Self::FetchUrl,
        Self::ImageGen,
    ];

    /// The name a template lists.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::WebSearch => "web_search",
            Self::WebFetch => "web_fetch",
            Self::XSearch => "x_search",
            Self::FetchUrl => "fetch_url",
            Self::ImageGen => "image_gen",
        }
    }

    /// The local wrapper of the hosted retrieval, when this tool is one.
    #[must_use]
    #[cfg(not(target_arch = "wasm32"))]
    pub const fn web_tool(self) -> Option<WebTool> {
        match self {
            Self::WebSearch => Some(WebTool::WebSearch),
            Self::WebFetch => Some(WebTool::WebFetch),
            Self::XSearch => Some(WebTool::XSearch),
            Self::FetchUrl | Self::ImageGen => None,
        }
    }

    /// The provider-hosted retrieval this tool wraps, when it wraps one.
    #[must_use]
    pub const fn hosted_retrieval(self) -> Option<HostedRetrievalTool> {
        match self {
            Self::WebSearch => Some(HostedRetrievalTool::WebSearch),
            Self::WebFetch => Some(HostedRetrievalTool::WebFetch),
            Self::XSearch => Some(HostedRetrievalTool::XSearch),
            Self::FetchUrl | Self::ImageGen => None,
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }
}

/// One validated entry of a template's `tools` list.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum SelectedTool {
    /// A closed optional tool.
    Optional(OptionalTool),
    /// `mcp:<id>`: every allowlisted tool of that server.
    McpServer(McpServerName),
    /// `mcp:<id>/<tool>`: one tool, by its MCP name before sanitization.
    McpTool {
        /// The configured server id.
        server: McpServerName,
        /// The tool's MCP name.
        tool: String,
    },
}

impl SelectedTool {
    /// Parses one list entry.
    ///
    /// # Errors
    ///
    /// Refuses a name outside the closed set and a malformed `mcp:` name.
    pub fn parse(name: &str) -> Result<Self, ToolSelectionError> {
        if let Some(tool) = OptionalTool::parse(name) {
            return Ok(Self::Optional(tool));
        }
        let Some(mcp) = name.strip_prefix("mcp:") else {
            return Err(ToolSelectionError::Unknown {
                name: name.to_owned(),
            });
        };
        let (server, tool) = match mcp.split_once('/') {
            Some((server, tool)) => (server, Some(tool)),
            None => (mcp, None),
        };
        let server =
            McpServerName::new(server).map_err(|_| ToolSelectionError::InvalidMcpServer {
                name: name.to_owned(),
            })?;
        let Some(tool) = tool else {
            return Ok(Self::McpServer(server));
        };
        if tool.is_empty()
            || tool.len() > MAX_MCP_TOOL_NAME_BYTES
            || tool
                .chars()
                .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(ToolSelectionError::InvalidMcpTool {
                name: name.to_owned(),
            });
        }
        Ok(Self::McpTool {
            server,
            tool: tool.to_owned(),
        })
    }

    fn server(&self) -> Option<&McpServerName> {
        match self {
            Self::Optional(_) => None,
            Self::McpServer(server) | Self::McpTool { server, .. } => Some(server),
        }
    }
}

impl fmt::Display for SelectedTool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Optional(tool) => formatter.write_str(tool.name()),
            Self::McpServer(server) => write!(formatter, "mcp:{server}"),
            Self::McpTool { server, tool } => write!(formatter, "mcp:{server}/{tool}"),
        }
    }
}

/// Why a template's `tools` list is refused at load.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolSelectionError {
    /// The name is neither a closed optional tool nor an `mcp:` name.
    Unknown {
        /// The name as written.
        name: String,
    },
    /// The same entry is listed twice.
    Duplicate {
        /// The name as written.
        name: String,
    },
    /// `mcp:<id>/<tool>` is listed beside `mcp:<id>`, which already
    /// includes it.
    CoveredByServer {
        /// The single-tool name as written.
        name: String,
        /// The server listed whole.
        server: McpServerName,
    },
    /// The server id breaks `[a-z][a-z0-9]{0,15}(_[a-z0-9]+)*`.
    InvalidMcpServer {
        /// The name as written.
        name: String,
    },
    /// The MCP tool part is empty, over 128 bytes, or has whitespace or
    /// control characters.
    InvalidMcpTool {
        /// The name as written.
        name: String,
    },
}

impl fmt::Display for ToolSelectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown { name } => write!(
                formatter,
                "unknown tool {name:?}; expected one of web_search, web_fetch, x_search, \
                 fetch_url, image_gen, mcp:<id> or mcp:<id>/<tool>"
            ),
            Self::Duplicate { name } => write!(formatter, "tool {name:?} is listed twice"),
            Self::CoveredByServer { name, server } => write!(
                formatter,
                "tool {name:?} is already included by mcp:{server}; list one or the other"
            ),
            Self::InvalidMcpServer { name } => write!(
                formatter,
                "tool {name:?} names an invalid MCP server id; an id matches \
                 [a-z][a-z0-9]{{0,15}}(_[a-z0-9]+)* within 32 bytes"
            ),
            Self::InvalidMcpTool { name } => write!(
                formatter,
                "tool {name:?} names an invalid MCP tool; the tool part is 1 to 128 bytes \
                 without whitespace"
            ),
        }
    }
}

impl std::error::Error for ToolSelectionError {}

/// A template's parsed and validated `tools` list, in the order written.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TemplateToolSelection {
    entries: Vec<SelectedTool>,
}

impl TemplateToolSelection {
    /// Parses a template's `tools` list.
    ///
    /// # Errors
    ///
    /// Refuses the first unknown, malformed, duplicate or covered entry.
    pub fn parse<I>(names: I) -> Result<Self, ToolSelectionError>
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        for name in names {
            let name = name.as_ref();
            let entry = SelectedTool::parse(name)?;
            if !seen.insert(entry.clone()) {
                return Err(ToolSelectionError::Duplicate {
                    name: name.to_owned(),
                });
            }
            entries.push(entry);
        }
        for entry in &entries {
            if let SelectedTool::McpTool { server, .. } = entry
                && seen.contains(&SelectedTool::McpServer(server.clone()))
            {
                return Err(ToolSelectionError::CoveredByServer {
                    name: entry.to_string(),
                    server: server.clone(),
                });
            }
        }
        Ok(Self { entries })
    }

    /// The entries in the order written.
    #[must_use]
    pub fn entries(&self) -> &[SelectedTool] {
        &self.entries
    }

    /// Whether the list is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The optional tools in deterministic bind order.
    pub(crate) fn ordered_optional_tools(&self) -> Vec<OptionalTool> {
        OptionalTool::ALL
            .into_iter()
            .filter(|tool| self.entries.contains(&SelectedTool::Optional(*tool)))
            .collect()
    }

    /// Plan the hosted line's optional tools in the same order as native.
    /// `available` is the exact route's qualified gateway capabilities, not
    /// configuration supplied by the operator.
    ///
    /// # Errors
    /// Returns the first requested tool the hosted line cannot serve.
    pub fn hosted_plan(
        &self,
        vertical: crate::hosted::account::Vertical,
        available: &[OptionalTool],
    ) -> Result<Vec<OptionalTool>, &SelectedTool> {
        for entry in self.entries() {
            match entry {
                SelectedTool::Optional(tool)
                    if available.contains(tool) && route::qualifies(vertical, *tool) => {}
                _ => return Err(entry),
            }
        }
        Ok(self.ordered_optional_tools())
    }

    /// The distinct MCP servers the list reaches, in id order.
    pub fn mcp_servers(&self) -> impl Iterator<Item = &McpServerName> {
        self.entries
            .iter()
            .filter_map(SelectedTool::server)
            .collect::<BTreeSet<_>>()
            .into_iter()
    }
}
