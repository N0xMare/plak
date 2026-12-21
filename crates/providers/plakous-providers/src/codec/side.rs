//! Isolated side requests: hosted web retrieval (Messages server tools,
//! `OpenAI` and xAI Responses tools), Codex `alpha/search`, and image
//! generation and edit. One wrapper call is one logical request on the
//! session's own route through its [`RouteTransport`]; the [`DispatchGuard`]
//! admits every physical request and a 401 claims the call's one refresh.
//! Retrieval bodies pass an allowlist and may replay a broken reply; an
//! images request retries only where no image can have been made.

use std::collections::BTreeSet;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use plakous_model::subscription_limit::SubscriptionRequestClass;
use plakous_model::{CancellationToken, ReasoningEffort, SafeDiagnostic};
use serde_json::{Value, json};

use crate::auth::custody::{CredentialFields, pinned};
use crate::codec::ReplaySafety;
use crate::dispatch::retry::{
    AttemptFacts, FailurePoint, Jitter, RetryBudget, RetryPolicy, transport_fault,
};
use crate::dispatch::{Admitted, DispatchGuard, Settled, preflight};
use crate::dispatch::{Client, Instant, error_body, joined, send, sleep};
use crate::registry::{HeaderList, RouteSpec};
use crate::transport::{
    Bytes, CancellationToken as HttpCancellationToken, ExchangeControl, Failure, HeaderMap,
    HeaderName, HeaderValue, Headers, Method, Origin, Phase, Request, RouteTransport, SseDecoder,
    SseLimits, TransmissionFact, sensitive_header_value,
};

const MESSAGES_WEB_SEARCH: &str = "web_search_20260318";
const MESSAGES_WEB_FETCH: &str = "web_fetch_20260318";
const WEB_SEARCH_SOURCES: &str = "web_search_call.action.sources";
const CODEX_SEARCH_PATH: &str = "/backend-api/codex/alpha/search";
const MAX_OUTPUT_TOKENS: u32 = 4096;
const MAX_CONTINUATIONS: usize = 3;
const X_SEARCH: &str = "type allowed_x_handles from_date to_date";
const RETRIEVAL_TIMEOUT: Duration = Duration::from_secs(120);
/// What one side request retrieves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResponsesRetrievalQuery {
    /// Hosted web search.
    WebSearch {
        /// The query.
        query: String,
        /// Only results from these domains.
        allowed_domains: Vec<String>,
        /// No results from these domains.
        blocked_domains: Vec<String>,
    },
    /// Hosted search of X posts (xAI only).
    PostSearch {
        /// The query.
        query: String,
        /// Only posts by these handles.
        handles: Vec<String>,
        /// Earliest post date, `YYYY-MM-DD`.
        from_date: Option<String>,
        /// Latest post date, `YYYY-MM-DD`.
        to_date: Option<String>,
    },
}
/// Bounded transport and backoff policy for one side request.
#[derive(Clone, Copy, Debug)]
pub struct RetrievalLimits {
    /// Bound through the complete response body.
    pub exchange_timeout: Duration,
    /// Deterministic test sample; otherwise sample each wait.
    pub jitter: Option<Jitter>,
}
impl Default for RetrievalLimits {
    fn default() -> Self {
        Self {
            exchange_timeout: RETRIEVAL_TIMEOUT,
            jitter: None,
        }
    }
}
const IMAGE_TIMEOUT: Duration = Duration::from_secs(300);
const DIRECT: [&str; 1] = ["direct"];
const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGE_RESPONSE_BYTES: usize = 48 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RETAINED_BYTES: usize = 4 * 1024 * 1024;
const MAX_BLOCKS: usize = 512;
const MAX_ITEMS: usize = 256;
const SSE_LIMITS: SseLimits = SseLimits {
    max_line_bytes: 4 * 1024 * 1024,
    max_event_bytes: 8 * 1024 * 1024,
};

/// A side request's failure class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SideErrorKind {
    /// Outside the route's allowlist or pins.
    InvalidRequest,
    Unauthorized,
    Rejected,
    /// The bounded retry could not complete.
    Unavailable,
    InvalidResponse,
    Cancelled,
}

/// A redacted side-request failure: the final HTTP refusal, if any, and the
/// physical requests attempted, retries included.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct SideError {
    pub kind: SideErrorKind,
    pub message: SafeDiagnostic,
    pub status: Option<u16>,
    pub physical: u32,
}

impl SideError {
    pub const fn kind(&self) -> SideErrorKind {
        self.kind
    }
    pub const fn status(&self) -> Option<u16> {
        self.status
    }
    pub const fn physical_requests(&self) -> u32 {
        self.physical
    }
    pub fn message(&self) -> &str {
        self.message.as_str()
    }

    pub fn new(kind: SideErrorKind, message: impl AsRef<str>) -> Self {
        let message = SafeDiagnostic::new(message);
        Self {
            kind,
            message,
            status: None,
            physical: 0,
        }
    }

    const fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    const fn after(mut self, physical: u32) -> Self {
        self.physical = physical;
        self
    }
}

fn invalid_request(message: impl AsRef<str>) -> SideError {
    SideError::new(SideErrorKind::InvalidRequest, message)
}

fn invalid_response(message: impl AsRef<str>) -> SideError {
    SideError::new(SideErrorKind::InvalidResponse, message)
}

fn rejected(message: impl AsRef<str>) -> SideError {
    SideError::new(SideErrorKind::Rejected, message)
}

/// One cited source, in first-reported order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Source {
    pub url: String,
    pub title: Option<String>,
}

/// Usage across one side request's exchanges; `hosted_requests` counts
/// hosted tool invocations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SideUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub hosted_requests: u64,
}

/// A retrieval's answer, unique sources and usage over its successful
/// exchanges; it never enters model history.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Retrieved {
    pub text: String,
    pub sources: Vec<Source>,
    pub usage: SideUsage,
    pub exchanges: usize,
}

impl Retrieved {
    /// Adds `url` unless it is empty or already cited.
    fn cite(&mut self, source: &Value) {
        let field = |key| {
            source
                .get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        };
        if let Some(url) = field("url")
            && !self.sources.iter().any(|known| known.url == url)
        {
            let title = field("title").map(str::to_owned);
            self.sources.push(Source {
                url: url.to_owned(),
                title,
            });
        }
    }
}

/// What one retrieval asks for. A page fetch (Messages only) names its URL
/// in the user message, because the provider fetches only URLs in the
/// conversation; post search is xAI only, with `YYYY-MM-DD` dates.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Query {
    WebSearch {
        query: String,
        allowed_domains: Vec<String>,
        blocked_domains: Vec<String>,
        /// Searches a Messages side request may run.
        max_uses: u8,
    },
    PageFetch {
        url: String,
        prompt: Option<String>,
    },
    PostSearch {
        query: String,
        handles: Vec<String>,
        from_date: Option<String>,
        to_date: Option<String>,
    },
}

impl Query {
    /// The allowed and blocked domains of a web search; none otherwise.
    fn domains(&self) -> (&[String], &[String]) {
        match self {
            Self::WebSearch {
                allowed_domains,
                blocked_domains,
                ..
            } => (allowed_domains, blocked_domains),
            _ => (&[], &[]),
        }
    }

    /// The one user message.
    #[must_use]
    pub fn prompt(&self) -> String {
        let ask = match self {
            Self::WebSearch { query, .. } => format!("Search the web for: {query}"),
            Self::PostSearch { query, .. } => format!("Search X posts for: {query}"),
            Self::PageFetch {
                url,
                prompt: Some(prompt),
            } => format!("Fetch {url} and answer: {prompt}"),
            Self::PageFetch { url, prompt: None } => format!("Fetch {url} and summarize it"),
        };
        format!("{ask}. Answer concisely and cite sources.")
    }
}

/// The lowest effort a model's ladder admits, by its wire name.
#[must_use]
pub fn lowest_effort(efforts: &[ReasoningEffort]) -> Option<&'static str> {
    [
        (ReasoningEffort::None, "none"),
        (ReasoningEffort::Low, "low"),
        (ReasoningEffort::Medium, "medium"),
        (ReasoningEffort::High, "high"),
        (ReasoningEffort::XHigh, "xhigh"),
        (ReasoningEffort::Max, "max"),
        (ReasoningEffort::Ultra, "ultra"),
    ]
    .into_iter()
    .find(|(effort, _)| efforts.contains(effort))
    .map(|(_, name)| name)
}

/// Which hosted facility a retrieval uses, with its route-specific inputs:
/// the Messages route's system blocks, metadata and adaptive thinking
/// effort, a Responses reasoning effort, or the fresh Codex request id.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Hosted {
    Messages {
        system: Vec<String>,
        metadata: Option<Value>,
        effort: Option<&'static str>,
    },
    OpenAi(Option<&'static str>),
    Xai(Option<&'static str>),
    CodexSearch(String),
    /// `OpenRouter` Chat with the gateway `web` plugin: the route's
    /// `reasoning` member and its `provider` restrictions.
    OpenRouter {
        reasoning: Option<Value>,
        provider: Value,
    },
}

/// One retrieval: the session's wire model id, the facility and the query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetrievalRequest {
    pub model: String,
    pub hosted: Hosted,
    pub query: Query,
}

/// Top-level members written in the given order; `None` is omitted.
struct Ordered(Vec<(&'static str, Value)>);

impl serde::Serialize for Ordered {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(key, value)| (key, value)))
    }
}

fn json_bytes(value: &impl serde::Serialize) -> Result<Vec<u8>, SideError> {
    serde_json::to_vec(value).map_err(|_| invalid_request("side request could not be encoded"))
}

fn encode(members: Vec<(&'static str, Option<Value>)>) -> Result<Vec<u8>, SideError> {
    json_bytes(&Ordered(
        members
            .into_iter()
            .filter_map(|(k, v)| Some((k, v?)))
            .collect(),
    ))
}

/// `tool` with `key: list` when the list is nonempty.
fn with_list(mut tool: Value, key: &str, list: &[String]) -> Value {
    if !list.is_empty() {
        tool[key] = json!(list);
    }
    tool
}

impl RetrievalRequest {
    /// The exact body, refusing a query the facility cannot express; a
    /// Messages continuation resends earlier paused content unchanged.
    pub fn body(&self, paused: &[Value]) -> Result<Vec<u8>, SideError> {
        let prompt = self.query.prompt();
        let model = Some(json!(self.model));
        let (effort, xai) = match &self.hosted {
            Hosted::Messages {
                system,
                metadata,
                effort,
            } => {
                let mut messages =
                    vec![json!({"role": "user", "content": [{"type": "text", "text": prompt}]})];
                if !paused.is_empty() {
                    messages.push(json!({"role": "assistant", "content": paused}));
                }
                let system: Vec<_> = system
                    .iter()
                    .map(|text| json!({"type": "text", "text": text}))
                    .collect();
                return encode(vec![
                    ("model", model),
                    ("max_tokens", Some(json!(MAX_OUTPUT_TOKENS))),
                    ("system", (!system.is_empty()).then(|| json!(system))),
                    ("messages", Some(json!(messages))),
                    ("tools", Some(json!([self.messages_tool()?]))),
                    ("thinking", effort.map(|_| json!({"type": "adaptive"}))),
                    (
                        "output_config",
                        effort.map(|effort| json!({"effort": effort})),
                    ),
                    ("metadata", metadata.clone()),
                    ("stream", Some(json!(true))),
                ]);
            }
            Hosted::CodexSearch(id) => return self.codex_body(id),
            Hosted::OpenRouter {
                reasoning,
                provider,
            } => return self.openrouter_body(reasoning.as_ref(), provider),
            Hosted::OpenAi(effort) => (effort, false),
            Hosted::Xai(effort) => (effort, true),
        };
        let input = json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": prompt}]}]);
        let search = matches!(self.query, Query::WebSearch { .. });
        encode(vec![
            ("model", model),
            ("input", Some(input)),
            ("tools", Some(json!([self.responses_tool(xai)?]))),
            ("tool_choice", Some(json!("required"))),
            ("include", search.then(|| json!([WEB_SEARCH_SOURCES]))),
            ("reasoning", effort.map(|effort| json!({"effort": effort}))),
            ("max_output_tokens", Some(json!(MAX_OUTPUT_TOKENS))),
            ("store", Some(json!(false))),
            ("stream", Some(json!(true))),
        ])
    }

    fn codex_body(&self, id: &str) -> Result<Vec<u8>, SideError> {
        let (Query::WebSearch { query, .. }, (allowed, [])) = (&self.query, self.query.domains())
        else {
            return Err(invalid_request(
                "this route only searches the web, excluding no domain",
            ));
        };
        let text = json!([{"type": "input_text", "text": query}]);
        json_bytes(&json!({
            "id": id,
            "model": self.model,
            "input": [{"type": "message", "role": "user", "content": text}],
            "commands": {"search_query": [with_list(json!({"q": query}), "domains", allowed)]},
            "max_output_tokens": MAX_OUTPUT_TOKENS,
        }))
    }

    fn openrouter_body(
        &self,
        reasoning: Option<&Value>,
        provider: &Value,
    ) -> Result<Vec<u8>, SideError> {
        let (Query::WebSearch { .. }, (allowed, blocked)) = (&self.query, self.query.domains())
        else {
            return Err(invalid_request("this route only searches the web"));
        };
        let plugin = json!({"id": "web", "engine": "exa", "max_results": 5});
        let plugin = with_list(plugin, "include_domains", allowed);
        let plugin = with_list(plugin, "exclude_domains", blocked);
        let message = json!([{"role": "user", "content": self.query.prompt()}]);
        encode(vec![
            ("model", Some(json!(self.model))),
            ("messages", Some(message)),
            ("max_tokens", Some(json!(MAX_OUTPUT_TOKENS))),
            ("reasoning", reasoning.cloned()),
            ("provider", Some(provider.clone())),
            ("plugins", Some(json!([plugin]))),
            ("stream", Some(json!(true))),
            ("stream_options", Some(json!({"include_usage": true}))),
        ])
    }

    fn messages_tool(&self) -> Result<Value, SideError> {
        let (allowed, blocked) = self.query.domains();
        match &self.query {
            Query::WebSearch { max_uses, .. } => {
                let tool = json!({"type": MESSAGES_WEB_SEARCH, "name": "web_search"});
                let mut tool = with_list(tool, "allowed_domains", allowed);
                (tool["allowed_callers"], tool["max_uses"]) = (json!(DIRECT), json!(max_uses));
                Ok(with_list(tool, "blocked_domains", blocked))
            }
            Query::PageFetch { .. } => Ok(json!({
                "type": MESSAGES_WEB_FETCH, "name": "web_fetch", "allowed_callers": DIRECT,
                "max_uses": 1, "citations": {"enabled": true}, "max_content_tokens": 20_000,
            })),
            Query::PostSearch { .. } => Err(invalid_request("this route does not search posts")),
        }
    }

    fn responses_tool(&self, xai: bool) -> Result<Value, SideError> {
        let (allowed, blocked) = self.query.domains();
        match (&self.query, xai) {
            (Query::WebSearch { .. }, true) if allowed.is_empty() || blocked.is_empty() => {
                let tool = with_list(json!({"type": "web_search"}), "allowed_domains", allowed);
                Ok(with_list(tool, "excluded_domains", blocked))
            }
            (Query::WebSearch { .. }, false) if blocked.is_empty() => {
                let mut tool = json!({"type": "web_search", "search_context_size": "medium"});
                if !allowed.is_empty() {
                    tool["filters"] = json!({"allowed_domains": allowed});
                }
                Ok(tool)
            }
            (Query::WebSearch { .. }, _) => Err(invalid_request(
                "this route's web search cannot take these allowed and excluded domains",
            )),
            (
                Query::PostSearch {
                    handles,
                    from_date,
                    to_date,
                    ..
                },
                true,
            ) => {
                let mut tool = with_list(json!({"type": "x_search"}), "allowed_x_handles", handles);
                for (key, date) in [("from_date", from_date), ("to_date", to_date)] {
                    if let Some(date) = date {
                        tool[key] = json!(date);
                    }
                }
                Ok(tool)
            }
            (Query::PostSearch { .. }, false) => {
                Err(invalid_request("this route does not search posts"))
            }
            (Query::PageFetch { .. }, _) => Err(invalid_request("this route does not fetch pages")),
        }
    }

    /// What replaying the exact body can cost, by the facility's allowlist:
    /// one known tool with only its known members, and only known top-level
    /// members. Anything nobody classified is a server effect.
    #[must_use]
    pub fn classify(&self, body: &[u8]) -> ReplaySafety {
        const MESSAGES: &str =
            "model max_tokens system messages tools thinking output_config metadata stream";
        const RESPONSES: &str =
            "model input tools tool_choice include reasoning max_output_tokens store stream";
        const SEARCH: &str = "type name allowed_callers max_uses allowed_domains blocked_domains";
        const FETCH: &str = "type name allowed_callers max_uses citations max_content_tokens";
        const WEB: &str = "type search_context_size filters allowed_domains excluded_domains";
        const CHAT: &str =
            "model messages max_tokens reasoning provider plugins stream stream_options";
        const PLUGIN: &str = "id engine max_results include_domains exclude_domains";
        let Ok(body) = serde_json::from_slice::<Value>(body) else {
            return ReplaySafety::ServerEffect;
        };
        let tool = body.pointer("/tools/0").unwrap_or(&Value::Null);
        let pure = match &self.hosted {
            Hosted::Messages { .. } => {
                one_tool(
                    &body,
                    MESSAGES,
                    &[(MESSAGES_WEB_SEARCH, SEARCH), (MESSAGES_WEB_FETCH, FETCH)],
                ) && tool.get("allowed_callers") == Some(&json!(DIRECT))
            }
            Hosted::OpenAi(_) | Hosted::Xai(_) => {
                one_tool(
                    &body,
                    RESPONSES,
                    &[("web_search", WEB), ("x_search", X_SEARCH)],
                ) && body.get("store") == Some(&json!(false))
                    && body.get("tool_choice") == Some(&json!("required"))
                    && body
                        .get("include")
                        .is_none_or(|v| v == &json!([WEB_SEARCH_SOURCES]))
                    && tool
                        .get("filters")
                        .is_none_or(|v| only(v, "allowed_domains"))
            }
            Hosted::CodexSearch(_) => codex_pure(&body),
            Hosted::OpenRouter { .. } => {
                let plugins = body.get("plugins").and_then(Value::as_array);
                let plugin = match plugins.map(Vec::as_slice) {
                    Some([plugin]) => plugin,
                    _ => &Value::Null,
                };
                only(&body, CHAT)
                    && str_at(plugin, "/id") == "web"
                    && str_at(plugin, "/engine") == "exa"
                    && only(plugin, PLUGIN)
            }
        };
        if pure {
            ReplaySafety::CostOnly
        } else {
            ReplaySafety::ServerEffect
        }
    }
}

/// Whether `value` is an object of only the space-separated `allowed` members.
fn only(value: &Value, allowed: &str) -> bool {
    let allowed = |key: &String| allowed.split_whitespace().any(|known| known == key);
    value
        .as_object()
        .is_some_and(|object| object.keys().all(allowed))
}

/// Only `members` at the top, and exactly one tool of a type in `tools`
/// carrying only that type's members.
fn one_tool(body: &Value, members: &str, tools: &[(&str, &str)]) -> bool {
    let tools_listed = body.get("tools").and_then(Value::as_array);
    let Some([tool]) = tools_listed.map(Vec::as_slice) else {
        return false;
    };
    let kind = str_at(tool, "/type");
    only(body, members)
        && tools
            .iter()
            .any(|(name, allowed)| kind == *name && only(tool, allowed))
}

/// Only known members, and commands that are one or more plain queries.
fn codex_pure(body: &Value) -> bool {
    let commands = body.get("commands").filter(|c| only(c, "search_query"));
    let queries = commands
        .and_then(|c| c.get("search_query"))
        .and_then(Value::as_array);
    let strings = |list: &Value| {
        list.as_array()
            .is_some_and(|l| l.iter().all(Value::is_string))
    };
    let plain = |query: &Value| {
        query.get("q").is_some_and(Value::is_string)
            && only(query, "q domains")
            && query.get("domains").is_none_or(strings)
    };
    only(body, "id model input commands settings max_output_tokens")
        && queries.is_some_and(|queries| !queries.is_empty() && queries.iter().all(plain))
}

/// Every side request is metered as inference.
const CLASS: SubscriptionRequestClass = SubscriptionRequestClass::Inference;

/// Mutates a lowered retrieval body in place before sending (e.g. Claude `cch`
/// attestation).
pub type BodyHook = fn(&mut [u8]) -> Result<(), &'static str>;

/// One session's side requests on its own route.
pub struct SideRoute {
    spec: &'static RouteSpec,
    origin: Origin,
    client: Client,
    headers: HeaderList,
    guard: DispatchGuard,
    timeout: Duration,
    jitter: Option<Jitter>,
    finalize: Option<BodyHook>,
}

#[cfg(not(target_arch = "wasm32"))]
fn route_client(transport: &RouteTransport, client: Client) -> Client {
    transport.client(client)
}

#[cfg(target_arch = "wasm32")]
fn route_client(transport: &RouteTransport, client: Client) -> Client {
    Client::relayed_route(transport, client.limits().clone()).unwrap_or(client)
}

#[derive(Default)]
struct Sends {
    total: u32,
    status: Option<u16>,
    settled: Option<Settled>,
}

impl Sends {
    fn stamp(&self, mut error: SideError) -> SideError {
        error.status = error.status.or(self.status);
        error.after(self.total)
    }
}

/// One physical request's outcome.
enum Attempt {
    Done(Received),
    Retry(FailurePoint, Option<Duration>, SideError),
    Unauthorized(SideError),
    Fatal(SideError),
}

impl From<SideError> for Attempt {
    fn from(error: SideError) -> Self {
        Self::Fatal(error)
    }
}

/// A broken reply a retrieval may replay and an images request may not.
const fn transient(error: SideError) -> Attempt {
    Attempt::Retry(FailurePoint::MidStream, None, error)
}

/// One logical exchange's fixed inputs.
struct Exchange<'a> {
    model: &'a str,
    path: &'a str,
    accept: &'static str,
    body: &'a [u8],
    start: &'a (dyn Fn() -> Collector + Send + Sync),
    image: bool,
}

impl SideRoute {
    /// Side requests on `spec` at `origin`, admitted by `guard`; `transport`
    /// decides whether `client` reaches upstream directly or through the
    /// credential gateway.
    #[must_use]
    pub fn new(
        spec: &'static RouteSpec,
        origin: Origin,
        client: Client,
        transport: &RouteTransport,
        guard: DispatchGuard,
    ) -> Self {
        Self {
            spec,
            origin,
            client: route_client(transport, client),
            headers: HeaderList::new(),
            guard,
            timeout: RETRIEVAL_TIMEOUT,
            jitter: None,
            finalize: None,
        }
    }

    /// Attaches a body-finalization hook invoked on every retrieval body after
    /// the allowlist check and before sending.
    #[must_use]
    pub const fn with_body_hook(mut self, hook: BodyHook) -> Self {
        self.finalize = Some(hook);
        self
    }

    /// The route's non-secret headers for every side request.
    #[must_use]
    pub fn with_headers(mut self, headers: HeaderList) -> Self {
        self.headers = headers;
        self
    }

    /// The retrieval exchange bound and a fixed backoff sample.
    #[must_use]
    pub const fn with_limits(mut self, timeout: Duration, jitter: Option<Jitter>) -> Self {
        self.timeout = timeout;
        self.jitter = jitter;
        self
    }

    /// Runs one retrieval to its answer, continuing a paused Messages turn;
    /// a body outside the allowlist is refused before dispatch.
    pub async fn retrieve(
        &self,
        request: &RetrievalRequest,
        cancellation: &CancellationToken,
    ) -> Result<Retrieved, SideError> {
        let mut sends = Sends::default();
        self.retrieve_inner(request, cancellation, &mut sends)
            .await
            .map_err(|error| sends.stamp(error))
    }

    async fn retrieve_inner(
        &self,
        request: &RetrievalRequest,
        cancellation: &CancellationToken,
        sends: &mut Sends,
    ) -> Result<Retrieved, SideError> {
        let mut guard = self.guard.for_call();
        let (path, accept) = match request.hosted {
            Hosted::CodexSearch(_) => (CODEX_SEARCH_PATH, "application/json"),
            _ => (self.spec.path, "text/event-stream"),
        };
        let call_item = match request.query {
            Query::PostSearch { .. } => "x_search_call",
            _ => "web_search_call",
        };
        let (mut content, mut usage) = (Vec::<Value>::new(), SideUsage::default());
        for exchange in 1..=MAX_CONTINUATIONS + 1 {
            let start = || {
                let grammar = match &request.hosted {
                    Hosted::CodexSearch(_) => {
                        return Collector::Document(Vec::new(), MAX_DOCUMENT_BYTES);
                    }
                    Hosted::Messages { effort, .. } => {
                        Grammar::Messages(MessagesStream::continuation(
                            &content,
                            matches!(request.query, Query::PageFetch { .. }),
                            effort.is_some(),
                        ))
                    }
                    Hosted::OpenAi(_) | Hosted::Xai(_) => Grammar::Responses(None),
                    Hosted::OpenRouter { .. } => Grammar::Chat(ChatStream::default()),
                };
                Collector::Sse(SseDecoder::new(SSE_LIMITS), Box::new(grammar))
            };
            let mut body = request.body(&content)?;
            if request.classify(&body) != ReplaySafety::CostOnly {
                return Err(invalid_request(
                    "side request body is outside the retrieval allowlist",
                ));
            }
            if let Some(f) = self.finalize {
                f(&mut body).map_err(invalid_request)?;
            }
            let spec = Exchange {
                model: &request.model,
                path,
                accept,
                body: &body,
                start: &start,
                image: false,
            };
            let (stop, blocks, used) = match self
                .exchange(&mut guard, &spec, cancellation, sends)
                .await?
            {
                Received::Terminal(terminal) => return assemble_responses(&terminal, call_item),
                Received::Document(document) => return decode_codex_search(&document),
                Received::Answer(retrieved) => return Ok(retrieved),
                Received::Messages(stop, blocks, used) => (stop, blocks, used),
            };
            usage = SideUsage {
                input_tokens: usage.input_tokens.saturating_add(used.input_tokens),
                output_tokens: usage.output_tokens.saturating_add(used.output_tokens),
                hosted_requests: usage.hosted_requests.saturating_add(used.hosted_requests),
            };
            content.extend(blocks);
            let retained: usize = content.iter().map(|block| block.to_string().len()).sum();
            if retained > MAX_RETAINED_BYTES {
                return Err(invalid_response("side request content exceeded its bound"));
            }
            match stop.as_str() {
                "pause_turn" => {}
                "end_turn" | "max_tokens" | "stop_sequence" => {
                    return assemble_messages(&content, usage, exchange);
                }
                "refusal" => return Err(rejected("the provider refused the side request")),
                other => {
                    let other = bounded_line(other, 64);
                    return Err(invalid_response(format!(
                        "side request stopped with {other:?}"
                    )));
                }
            }
        }
        let message =
            format!("the provider paused the side request over {MAX_CONTINUATIONS} times");
        Err(SideError::new(SideErrorKind::Unavailable, message))
    }

    /// Runs one images request; only an unsent request, a rate limit and an
    /// opted-in wrapped overload are retried.
    pub async fn image(
        &self,
        request: &ImageRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, SideError> {
        let body = request.body()?;
        let start = || Collector::Document(Vec::new(), MAX_IMAGE_RESPONSE_BYTES);
        let (path, accept) = (request.path(), "application/json");
        let spec = Exchange {
            model: &request.model,
            path,
            accept,
            body: &body,
            start: &start,
            image: true,
        };
        let mut sends = Sends::default();
        self.exchange(&mut self.guard.for_call(), &spec, cancellation, &mut sends)
            .await
            .and_then(|reply| match reply {
                Received::Document(document) => decode_image(&document),
                _ => Err(invalid_response("the images reply was not a document")),
            })
            .map_err(|error| sends.stamp(error))
    }

    /// One logical exchange under the turn retry policy: admission before
    /// every physical request and the call's one refresh on a 401.
    async fn exchange(
        &self,
        guard: &mut DispatchGuard,
        spec: &Exchange<'_>,
        cancellation: &CancellationToken,
        sends: &mut Sends,
    ) -> Result<Received, SideError> {
        let tokens = u64::try_from(spec.body.len() / 4)
            .unwrap_or(u64::MAX)
            .max(1);
        let mut facts = AttemptFacts {
            replay_safety: ReplaySafety::CostOnly,
            ..AttemptFacts::default()
        };
        let budget = RetryBudget::default();
        let mut waited = Duration::ZERO;
        let mut unauthorized = None;
        loop {
            let started = Instant::now();
            let timeout = if spec.image {
                IMAGE_TIMEOUT
            } else {
                self.timeout
            };
            let deadline = started.checked_add(timeout).unwrap_or(started);
            let admitted = preflight(cancellation, deadline, async {
                match sends.settled {
                    Some(previous) if unauthorized.is_some() => {
                        guard.on_unauthorized(&previous, CLASS, tokens).await
                    }
                    Some(previous) => guard.readmit(&previous, CLASS, tokens),
                    None => guard.admit(CLASS, tokens).await,
                }
            })
            .await
            .map_err(|error| admission_error(&error, unauthorized.take()))?;
            unauthorized = None;
            facts.physical += 1;
            let (point, retry_after, error) = match self
                .once(admitted, spec, cancellation, deadline, sends)
                .await
            {
                Attempt::Done(received) => return Ok(received),
                Attempt::Unauthorized(error) if budget.permits_renewal(facts) => {
                    unauthorized = Some(error);
                    continue;
                }
                Attempt::Unauthorized(error) | Attempt::Fatal(error) => return Err(error),
                Attempt::Retry(point, retry_after, error) => (point, retry_after, error),
            };
            facts.record(point);
            let jitter = self.jitter.unwrap_or_else(Jitter::random);
            let Some(delay) = RetryPolicy::TURN
                .next_wait(facts, facts.physical, point, retry_after, waited, jitter)
                .delay()
            else {
                return Err(error);
            };
            waited = waited.saturating_add(delay);
            tokio::select! {
                () = sleep(delay) => {}
                () = cancellation.clone().cancelled() => return Err(cancelled()),
            }
        }
    }

    /// One physical request: fields at the admitted fence, the pin check,
    /// the send, settlement from the transport's proof, then the body.
    async fn once(
        &self,
        mut admitted: Admitted,
        spec: &Exchange<'_>,
        cancellation: &CancellationToken,
        deadline: Instant,
        sends: &mut Sends,
    ) -> Attempt {
        let built = match preflight(cancellation, deadline, admitted.fields()).await {
            Ok(mut fields) => {
                let hold = fields.take_hold();
                self.request(spec, fields).map(|request| (request, hold))
            }
            Err(error) => Err(admission_error(&error, None)),
        };
        let (request, hold) = match built {
            Ok(built) => built,
            Err(error) => {
                let _ = admitted.settle(TransmissionFact::NotStarted);
                return error.into();
            }
        };
        let http = HttpCancellationToken::new();
        #[cfg(not(target_arch = "wasm32"))]
        let deadline = deadline.into_std();
        let control =
            ExchangeControl::streaming(deadline, http.clone()).with_body_deadline(Some(deadline));
        sends.total += 1;
        sends.status = None;
        let exchanged = joined(send(&self.client, request, control), cancellation, &http).await;
        sends.settled = Some(admitted.settle(match &exchanged {
            Ok(_) => TransmissionFact::MayHaveTransmitted,
            Err(failure) => failure.transmission(),
        }));
        drop(hold);
        if cancellation.is_cancelled() {
            return cancelled().into();
        }
        let response = match exchanged {
            Ok(response) => response,
            Err(failure) => {
                let point = transport_point(failure);
                let sent = matches!(point, FailurePoint::AfterSend | FailurePoint::MidStream);
                if (spec.image && sent) || transport_fault(failure).is_none() {
                    return unavailable(failure).into();
                }
                return Attempt::Retry(point, None, unavailable(failure));
            }
        };
        let status = response.status.as_u16();
        sends.status = Some(status);
        let disabled = crate::transport::retry_disabled(&response.headers);
        if status != 200 {
            let headers = response.headers;
            let retry_after = headers
                .get(&HeaderName::from_static("retry-after"))
                .and_then(|value| value.to_str().ok())
                .and_then(crate::dispatch::retry::retry_after);
            let body = response.body;
            let Ok(body) = error_body(body, cancellation, &http).await else {
                return invalid_response("side request error body exceeded its bound").into();
            };
            if cancellation.is_cancelled() {
                return cancelled().into();
            }
            return self.refusal(spec, status, &headers, &body, retry_after);
        }
        let mut collector = (spec.start)();
        let mut body = response.body;
        let attempt = loop {
            let next = joined(body.next_chunk(), cancellation, &http).await;
            if cancellation.is_cancelled() {
                break cancelled().into();
            }
            match next {
                Some(Ok(chunk)) => {
                    if let Err(attempt) = collector.push(&chunk) {
                        break attempt;
                    }
                }
                Some(Err(failure)) if transport_fault(failure).is_none() => {
                    break unavailable(failure).into();
                }
                Some(Err(failure)) => break transient(unavailable(failure)),
                None => {
                    break collector
                        .finish(self.spec.protocol.starts_with("xai."))
                        .map_or_else(|a| a, Attempt::Done);
                }
            }
        };
        let _ = body.close().await;
        match attempt {
            Attempt::Retry(_, _, error) if spec.image || disabled => error.into(),
            attempt => attempt,
        }
    }

    /// The exact request: route headers, then the credential fields, each a
    /// header the matching pin names. An off-pin URL is refused unsent.
    fn request(&self, spec: &Exchange<'_>, fields: CredentialFields) -> Result<Request, SideError> {
        let scheme = if self.origin.is_plain_http() {
            "http"
        } else {
            "https"
        };
        let origin = format!("{scheme}://{}", self.origin.binding_authority());
        let pin = pinned(self.spec.pins, "POST", &origin, spec.path)
            .ok_or_else(|| invalid_request("the side request URL is outside the route's pins"))?;
        let mut headers = HeaderMap::new();
        headers.insert("accept", HeaderValue::from_static(spec.accept));
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        for (name, value) in self.headers.iter() {
            headers.append(name.clone(), value.clone());
        }
        let unauthorized = |message| SideError::new(SideErrorKind::Unauthorized, message);
        if !crate::registry::pins::matches_fields(pin, &fields) {
            return Err(unauthorized(
                "credential headers do not match the route pin",
            ));
        }
        for (name, field) in fields {
            let name = HeaderName::from_bytes(name.as_bytes());
            let value = sensitive_header_value(field.into_header_bytes());
            let (Ok(name), Ok(value)) = (name, value) else {
                return Err(unauthorized("a credential field is not a valid header"));
            };
            headers.insert(name, value);
        }
        let body = Bytes::copy_from_slice(spec.body);
        let limits = self.client.limits();
        Request::new(
            self.origin.clone(),
            Method::POST,
            spec.path,
            headers,
            body,
            limits,
        )
        .map_err(|_| invalid_request("the side request could not be built"))
    }

    /// Classifies a non-success head: the route's own refusal first (never
    /// for a credential status), then a wrapped overload, then retryable
    /// statuses, then a 401 that claims the call's one refresh.
    fn refusal(
        &self,
        spec: &Exchange<'_>,
        status: u16,
        headers: &Headers,
        body: &[u8],
        retry_after: Option<Duration>,
    ) -> Attempt {
        let image = spec.image;
        if !matches!(status, 401 | 403)
            && let Some(classify) = self.spec.hooks.classify_error
            && let Some(error) = classify(spec.model, status, headers, body)
        {
            return rejected(error.message()).with_status(status).into();
        }
        let error = status_error(status, status, body);
        if crate::transport::retry_disabled(headers) || error.kind == SideErrorKind::Rejected {
            return error.into();
        }
        if self.spec.hooks.wrapped_overload
            && status == 401
            && crate::dispatch::errors::wraps_upstream_overload(body)
        {
            let error = status_error(401, 503, body);
            return Attempt::Retry(FailurePoint::Refused, retry_after, error);
        }
        if (!image || status == 429)
            && let Some(point) = RetryPolicy::status_failure_point(status)
        {
            return Attempt::Retry(point, retry_after, error);
        }
        if status == 401 {
            Attempt::Unauthorized(error)
        } else {
            error.into()
        }
    }
}

fn admission_error(error: &plakous_model::ModelError, rejected: Option<SideError>) -> SideError {
    use plakous_model::ModelErrorKind;
    match error.kind() {
        ModelErrorKind::Cancelled => cancelled(),
        ModelErrorKind::Timeout | ModelErrorKind::ResourceLimit => {
            SideError::new(SideErrorKind::Unavailable, error.message())
        }
        _ => {
            rejected.unwrap_or_else(|| SideError::new(SideErrorKind::Unauthorized, error.message()))
        }
    }
}

fn cancelled() -> SideError {
    SideError::new(SideErrorKind::Cancelled, "the side request was cancelled")
}

/// The replay point from transport proof, never from error prose.
fn transport_point(failure: Failure) -> FailurePoint {
    let unreached = matches!(
        failure.phase(),
        Phase::Resolution | Phase::Connect | Phase::Tls
    );
    match failure.transmission() {
        TransmissionFact::NotStarted if unreached => FailurePoint::Unreachable,
        TransmissionFact::NotStarted | TransmissionFact::RequestIncomplete => FailurePoint::Refused,
        TransmissionFact::MayHaveTransmitted => FailurePoint::AfterSend,
    }
}

fn unavailable(failure: Failure) -> SideError {
    let phase = match failure.phase() {
        Phase::Resolution => "DNS resolution",
        Phase::Connect => "connect",
        Phase::Tls => "TLS",
        Phase::RequestWrite | Phase::RequestWriteOrResponseHead => "request write",
        Phase::ResponseHead => "response head",
        _ => "response stream",
    };
    let message = format!("the provider was unreachable ({phase} failed)");
    SideError::new(SideErrorKind::Unavailable, message)
}

/// One bounded line of a provider error body, never the raw body.
fn status_error(wire: u16, classified: u16, body: &[u8]) -> SideError {
    let value = serde_json::from_slice::<Value>(body).unwrap_or_default();
    let detail = match value.get("error") {
        Some(error @ Value::Object(_)) => {
            let code = error.get("type").or_else(|| error.get("code"));
            Some((code, str_at(error, "/message")))
        }
        Some(Value::String(message)) => Some((value.get("code"), message.as_str())),
        _ => None,
    };
    let kind = match classified {
        _ if crate::dispatch::errors::terminal_kind(&value).is_some() => SideErrorKind::Rejected,
        401 | 403 => SideErrorKind::Unauthorized,
        408 | 429 | 500..=599 => SideErrorKind::Unavailable,
        _ => SideErrorKind::Rejected,
    };
    let label = if wire == classified {
        format!("HTTP {wire}")
    } else {
        format!("HTTP {wire} wrapping upstream HTTP {classified}")
    };
    let label = match detail {
        Some((code, message)) => {
            let code = code.and_then(Value::as_str).unwrap_or("error");
            format!("{label}, {code}: {}", bounded_line(message, 300))
        }
        None => label,
    };
    SideError::new(
        kind,
        format!("the provider refused the side request ({label})"),
    )
    .with_status(wire)
}

/// What one exchange read.
enum Received {
    /// A Responses terminal response object.
    Terminal(Value),
    /// One bounded JSON document.
    Document(Vec<u8>),
    /// A Messages exchange's stop reason, content blocks and usage.
    Messages(String, Vec<Value>, SideUsage),
    /// A Chat exchange's whole answer.
    Answer(Retrieved),
}

/// One exchange's body reader.
enum Collector {
    Sse(SseDecoder, Box<Grammar>),
    Document(Vec<u8>, usize),
}

impl Collector {
    fn push(&mut self, bytes: &[u8]) -> Result<(), Attempt> {
        match self {
            Self::Sse(sse, grammar) => {
                let mut result = Ok(());
                sse.push_until(bytes, |frame| {
                    result = grammar.event(frame.event(), frame.data());
                    result.is_err()
                })
                .map_err(|_| invalid_response("side request SSE was malformed"))?;
                result
            }
            Self::Document(document, limit) => {
                if document.len().saturating_add(bytes.len()) > *limit {
                    return Err(invalid_response("side request reply exceeded its bound").into());
                }
                document.extend_from_slice(bytes);
                Ok(())
            }
        }
    }

    fn finish(self, strict: bool) -> Result<Received, Attempt> {
        let (mut sse, mut grammar) = match self {
            Self::Sse(sse, grammar) => (sse, grammar),
            Self::Document(document, _) => return Ok(Received::Document(document)),
        };
        let frames = sse
            .finish_framed(strict)
            .map_err(|_| invalid_response("side request SSE was malformed"))?
            .ok_or_else(|| transient(invalid_response("side request SSE was truncated")))?;
        frames
            .iter()
            .try_for_each(|frame| grammar.event(frame.event(), frame.data()))?;
        let ended = |what: &str| {
            let message = format!("the side request stream ended before {what}");
            transient(SideError::new(SideErrorKind::Unavailable, message))
        };
        match *grammar {
            Grammar::Responses(terminal) => terminal
                .map(Received::Terminal)
                .ok_or_else(|| ended("its terminal response")),
            Grammar::Chat(stream) => stream.outcome().map(Received::Answer),
            Grammar::Messages(stream) if !stream.stopped || stream.open.is_some() => {
                Err(ended("message_stop"))
            }
            Grammar::Messages(stream) => {
                let stop = stream.stop;
                let stop = stop.ok_or_else(|| invalid_response("side request omitted its stop"))?;
                if stop != "pause_turn" && !stream.pending.is_empty() {
                    return Err(invalid_response("side request omitted a tool result").into());
                }
                Ok(Received::Messages(stop, stream.blocks, stream.usage))
            }
        }
    }
}

/// A side request's event grammar; Responses keeps only its terminal object.
enum Grammar {
    Messages(MessagesStream),
    Responses(Option<Value>),
    Chat(ChatStream),
}

impl Grammar {
    fn event(&mut self, name: Option<&str>, data: &str) -> Result<(), Attempt> {
        if let Self::Chat(stream) = self {
            if stream.done {
                return Err(invalid_response("side request event after [DONE]").into());
            }
            if data.trim() == "[DONE]" {
                if stream.finish.is_none() {
                    return Err(
                        invalid_response("side request ended before its finish reason").into(),
                    );
                }
                stream.done = true;
                return Ok(());
            }
        }
        if data == "[DONE]" {
            return Ok(());
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|_| invalid_response("side request event was not JSON"))?;
        let kind = str_at(&value, "/type");
        if name.is_some_and(|name| name != kind) {
            return Err(invalid_response("side request event name disagreed with its type").into());
        }
        match self {
            Self::Messages(stream) => stream.event(kind, &value),
            Self::Chat(stream) => stream.event(&value),
            Self::Responses(Some(_)) => {
                Err(invalid_response("side request event after its terminal response").into())
            }
            Self::Responses(terminal) => match kind {
                "response.completed" | "response.incomplete" => {
                    let response = value.get("response").cloned().unwrap_or_default();
                    if !response.is_object() {
                        return Err(
                            invalid_response("side request terminal had no response").into()
                        );
                    }
                    let reason = str_at(&response, "/incomplete_details/reason");
                    if kind == "response.incomplete" && reason != "max_output_tokens" {
                        return Err(
                            rejected("the provider left the side request incomplete").into()
                        );
                    }
                    *terminal = Some(response);
                    Ok(())
                }
                "response.failed" => Err(provider_failure(value.pointer("/response/error"))),
                "error" => Err(provider_failure(Some(value.get("error").unwrap_or(&value)))),
                _ if kind.starts_with("response.") => Ok(()),
                _ => Err(unexpected("event", kind).into()),
            },
        }
    }
}

fn unexpected(what: &str, kind: &str) -> SideError {
    let kind = bounded_line(kind, 64);
    invalid_response(format!("side request carried unexpected {what} {kind:?}"))
}

/// A mid-stream provider failure: a server error or rate limit is transient.
fn provider_failure(error: Option<&Value>) -> Attempt {
    if error
        .and_then(crate::dispatch::errors::terminal_kind)
        .is_some()
    {
        return rejected("the provider refused the side request").into();
    }
    let code = error.and_then(|error| error.get("code").or_else(|| error.get("type")));
    let code = bounded_line(code.and_then(Value::as_str).unwrap_or("error"), 64);
    let message = format!("the provider failed the side request mid-stream ({code})");
    match code.as_str() {
        "server_error" | "rate_limit_exceeded" | "overloaded" | "internal_error" => {
            transient(SideError::new(SideErrorKind::Unavailable, message))
        }
        _ => rejected(message).into(),
    }
}

/// The Messages side grammar: exactly the server-tool blocks the body
/// offered, kept verbatim to send back on a `pause_turn` continuation. The
/// open block takes its deltas in place; tool input JSON gathers beside it.
#[derive(Default)]
struct MessagesStream {
    fetch: bool,
    pending: BTreeSet<String>,
    thinking: bool,
    stopped: bool,
    blocks: Vec<Value>,
    open: Option<(Value, String)>,
    stop: Option<String>,
    usage: SideUsage,
    server_tool_ids: BTreeSet<String>,
}

fn u64_at(value: &Value, pointer: &str) -> u64 {
    value.pointer(pointer).and_then(Value::as_u64).unwrap_or(0)
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value.pointer(pointer).and_then(Value::as_str).unwrap_or("")
}

impl MessagesStream {
    fn continuation(blocks: &[Value], fetch: bool, thinking: bool) -> Self {
        let mut stream = Self {
            fetch,
            thinking,
            ..Self::default()
        };
        for block in blocks {
            if block["type"] == "server_tool_use" {
                let id = str_at(block, "/id");
                stream.server_tool_ids.insert(id.into());
                stream.pending.insert(id.into());
            } else if let Some(id) = block["tool_use_id"].as_str() {
                stream.pending.remove(id);
            }
        }
        stream
    }
    fn event(&mut self, kind: &str, value: &Value) -> Result<(), Attempt> {
        if self.stopped {
            return Err(invalid_response("side request event after message_stop").into());
        }
        let usage = |pointer: &str| value.pointer(pointer).and_then(Value::as_u64);
        match kind {
            "ping" => {}
            "error" => {
                let code = value.pointer("/error/type").and_then(Value::as_str);
                let code = bounded_line(code.unwrap_or("error"), 64);
                let message = format!("the provider failed the side request mid-stream ({code})");
                let error = SideError::new(SideErrorKind::Unavailable, message);
                return Err(if code == "overloaded_error" {
                    transient(error)
                } else {
                    error.into()
                });
            }
            "message_start" => {
                self.usage.input_tokens = u64_at(value, "/message/usage/input_tokens");
                self.usage.output_tokens = u64_at(value, "/message/usage/output_tokens");
            }
            "content_block_start" => self.block_start(value)?,
            "content_block_delta" => self.block_delta(value)?,
            "content_block_stop" => {
                if value["index"].as_u64() != u64::try_from(self.blocks.len()).ok() {
                    return Err(invalid_response("side request stopped the wrong block").into());
                }
                self.block_stop()?;
            }
            "message_delta" => {
                if let Some(stop) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop = Some(stop.to_owned());
                }
                let SideUsage {
                    input_tokens,
                    output_tokens,
                    ..
                } = self.usage;
                self.usage.input_tokens = usage("/usage/input_tokens").unwrap_or(input_tokens);
                self.usage.output_tokens = usage("/usage/output_tokens").unwrap_or(output_tokens);
                let hosted = u64_at(value, "/usage/server_tool_use/web_search_requests")
                    .saturating_add(u64_at(value, "/usage/server_tool_use/web_fetch_requests"));
                if hosted > 0 {
                    self.usage.hosted_requests = hosted;
                }
            }
            "message_stop" => self.stopped = true,
            _ => return Err(unexpected("event", kind).into()),
        }
        Ok(())
    }

    fn block_start(&mut self, value: &Value) -> Result<(), SideError> {
        let index = value.get("index").and_then(Value::as_u64);
        if self.open.is_some()
            || index != u64::try_from(self.blocks.len()).ok()
            || self.blocks.len() >= MAX_BLOCKS
        {
            return Err(invalid_response(
                "side request blocks overlap, skip or exceed the bound",
            ));
        }
        let block = value.get("content_block").cloned().unwrap_or_default();
        let (kind, id) = (str_at(&block, "/type"), str_at(&block, "/id"));
        let (tool, result) = if self.fetch {
            ("web_fetch", "web_fetch_tool_result")
        } else {
            ("web_search", "web_search_tool_result")
        };
        match kind {
            "text" => {}
            kind if kind == result && self.pending.remove(str_at(&block, "/tool_use_id")) => {}
            "thinking" | "redacted_thinking" if self.thinking => {}
            "server_tool_use"
                if str_at(&block, "/name") == tool
                    && !id.is_empty()
                    && self.server_tool_ids.insert(id.to_owned()) =>
            {
                self.pending.insert(id.to_owned());
            }
            "server_tool_use" => {
                return Err(invalid_response(
                    "side request used a server tool it did not offer",
                ));
            }
            other => return Err(unexpected("block", other)),
        }
        self.open = Some((block, String::new()));
        Ok(())
    }

    fn block_delta(&mut self, value: &Value) -> Result<(), SideError> {
        let index = u64::try_from(self.blocks.len()).ok();
        let open = self.open.as_mut();
        let (block, input) = open
            .filter(|_| value.get("index").and_then(Value::as_u64) == index)
            .ok_or_else(|| invalid_response("side request delta for no open block"))?;
        // Each text delta names the block member it extends.
        let key = match (str_at(block, "/type"), str_at(value, "/delta/type")) {
            ("text", "text_delta") => "text",
            ("thinking", "thinking_delta") => "thinking",
            ("thinking", "signature_delta") => "signature",
            ("server_tool_use", "input_json_delta") => {
                input.push_str(str_at(value, "/delta/partial_json"));
                return Ok(());
            }
            ("text", "citations_delta") => {
                let citation = value
                    .pointer("/delta/citation")
                    .cloned()
                    .unwrap_or_default();
                match &mut block["citations"] {
                    Value::Array(citations) => citations.push(citation),
                    slot => *slot = json!([citation]),
                }
                return Ok(());
            }
            _ => {
                return Err(invalid_response(
                    "side request delta does not fit its block",
                ));
            }
        };
        let delta = str_at(value, &format!("/delta/{key}"));
        match &mut block[key] {
            Value::String(text) => text.push_str(delta),
            slot => *slot = delta.into(),
        }
        Ok(())
    }

    fn block_stop(&mut self) -> Result<(), SideError> {
        let open = self.open.take();
        let (mut block, input) =
            open.ok_or_else(|| invalid_response("side request stopped no open block"))?;
        let uncited = block["citations"].as_array().is_none_or(Vec::is_empty);
        if str_at(&block, "/type") == "text"
            && uncited
            && let Some(block) = block.as_object_mut()
        {
            block.remove("citations");
        }
        if !input.is_empty() {
            block["input"] = serde_json::from_str(&input)
                .map_err(|_| invalid_response("side request tool input was not JSON"))?;
        }
        self.blocks.push(block);
        Ok(())
    }
}

/// The members one Chat side-request delta may carry; tool calls were not
/// asked for.
const CHAT_DELTA: &str =
    "role content annotations refusal reasoning reasoning_content reasoning_details";

/// The Chat side grammar: the answer text, `url_citation` sources, the
/// first finish reason and the final usage.
#[derive(Default)]
struct ChatStream {
    done: bool,
    answer: Retrieved,
    finish: Option<String>,
}

impl ChatStream {
    fn event(&mut self, value: &Value) -> Result<(), Attempt> {
        if self.finish.is_some() && (!value["usage"].is_object() || !value["error"].is_null()) {
            return Err(invalid_response("side request content after finish").into());
        }
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            let code = error.get("code").and_then(Value::as_u64);
            let detail = bounded_line(str_at(error, "/message"), 300);
            let message = format!("the provider failed the side request mid-stream ({detail})");
            return Err(
                if matches!(code, Some(429 | 500..=599))
                    && crate::dispatch::errors::terminal_kind(error).is_none()
                {
                    transient(SideError::new(SideErrorKind::Unavailable, message))
                } else {
                    rejected(message).into()
                },
            );
        }
        let choices = match value.get("choices") {
            None | Some(Value::Null) => &[][..],
            Some(Value::Array(choices)) => choices.as_slice(),
            Some(_) => return Err(invalid_response("side request choices were not a list").into()),
        };
        if choices.is_empty() && !value["usage"].is_object() {
            return Err(invalid_response("side request omitted its choice").into());
        }
        for choice in choices {
            if choices.len() != 1 || self.finish.is_some() || choice["index"].as_u64() != Some(0) {
                let error = invalid_response("side request returned more than one choice");
                return Err(error.into());
            }
            match choice.get("delta") {
                None | Some(Value::Null) => {}
                Some(delta) if only(delta, CHAT_DELTA) => self.delta(delta)?,
                Some(_) => {
                    let error = invalid_response("side request carried an unexpected delta member");
                    return Err(error.into());
                }
            }
            if self.finish.is_none()
                && let Some(finish) = choice.get("finish_reason").and_then(Value::as_str)
            {
                self.finish = Some(finish.to_owned());
            }
        }
        if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
            let used = &mut self.answer.usage;
            used.input_tokens = u64_at(usage, "/prompt_tokens");
            used.output_tokens = u64_at(usage, "/completion_tokens");
            let searches = usage.pointer("/server_tool_use/web_search_requests");
            if let Some(searches) = searches.and_then(Value::as_u64) {
                used.hosted_requests = searches;
            }
        }
        Ok(())
    }

    fn delta(&mut self, delta: &Value) -> Result<(), SideError> {
        match delta.get("content") {
            None | Some(Value::Null) => {}
            Some(Value::String(text)) => {
                if self.answer.text.len().saturating_add(text.len()) > MAX_RETAINED_BYTES {
                    return Err(invalid_response("side request answer exceeded its bound"));
                }
                self.answer.text.push_str(text);
            }
            Some(_) => return Err(invalid_response("side request content was not text")),
        }
        let annotations = match delta.get("annotations") {
            None | Some(Value::Null) => return Ok(()),
            Some(Value::Array(annotations)) => annotations,
            Some(_) => return Err(invalid_response("side request annotations were not a list")),
        };
        for annotation in annotations {
            let citation = annotation.get("url_citation").unwrap_or(&Value::Null);
            if str_at(annotation, "/type") != "url_citation" || str_at(citation, "/url").is_empty()
            {
                return Err(invalid_response(
                    "side request carried an annotation other than a url_citation",
                ));
            }
            if self.answer.sources.len() >= MAX_ITEMS {
                return Err(invalid_response(
                    "side request cited more sources than its bound",
                ));
            }
            self.answer.cite(citation);
        }
        Ok(())
    }

    fn outcome(mut self) -> Result<Retrieved, Attempt> {
        if !self.done {
            return Err(transient(SideError::new(
                SideErrorKind::Unavailable,
                "side request stream ended before [DONE]",
            )));
        }
        match self.finish.as_deref() {
            Some("stop" | "length") => {}
            None => {
                let message = "the side request stream ended before its finish reason";
                return Err(transient(SideError::new(
                    SideErrorKind::Unavailable,
                    message,
                )));
            }
            Some("content_filter") => {
                return Err(rejected("the provider refused the side request").into());
            }
            Some(other) => return Err(unexpected("finish reason", other).into()),
        }
        let used = &mut self.answer.usage;
        used.hosted_requests = used.hosted_requests.max(1);
        self.answer.exchanges = 1;
        Ok(self.answer)
    }
}

/// One whitespace-collapsed line of at most `max` bytes, cut at a character
/// boundary.
fn bounded_line(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.len() <= max {
        return line;
    }
    let end = (0..=max)
        .rev()
        .find(|end| line.is_char_boundary(*end))
        .unwrap_or(0);
    format!("{}...", &line[..end])
}

/// The answer and sources of a whole Messages side request: the answer is
/// the text after the last tool result.
fn assemble_messages(
    content: &[Value],
    usage: SideUsage,
    exchanges: usize,
) -> Result<Retrieved, SideError> {
    let mut retrieved = Retrieved {
        usage,
        exchanges,
        ..Retrieved::default()
    };
    let (mut errors, mut answer_from) = (Vec::new(), 0);
    for (index, block) in content.iter().enumerate() {
        let inner = block.get("content").unwrap_or(&Value::Null);
        match str_at(block, "/type") {
            "web_search_tool_result" if inner.is_array() => {
                answer_from = index + 1;
                inner
                    .as_array()
                    .into_iter()
                    .flatten()
                    .for_each(|r| retrieved.cite(r));
            }
            "web_fetch_tool_result" if str_at(inner, "/type") == "web_fetch_result" => {
                answer_from = index + 1;
                let title = inner.pointer("/content/title");
                retrieved.cite(&json!({"url": inner.get("url"), "title": title}));
            }
            "web_search_tool_result" | "web_fetch_tool_result" => {
                answer_from = index + 1;
                errors.push(bounded_line(str_at(inner, "/error_code"), 64));
            }
            "text" => {
                let citations = block.get("citations").and_then(Value::as_array);
                citations
                    .into_iter()
                    .flatten()
                    .for_each(|c| retrieved.cite(c));
            }
            _ => {}
        }
    }
    let answer = content[answer_from..]
        .iter()
        .filter(|b| str_at(b, "/type") == "text");
    retrieved.text = answer.map(|block| str_at(block, "/text")).collect();
    if retrieved.text.trim().is_empty()
        && let Some(code) = errors.first()
    {
        let code = if code.is_empty() {
            "unknown_error"
        } else {
            code
        };
        return Err(rejected(format!(
            "the provider's retrieval failed ({code})"
        )));
    }
    Ok(retrieved)
}

/// The answer and sources of a Responses terminal: only assistant messages,
/// reasoning items and calls of the offered tool are admitted.
fn assemble_responses(terminal: &Value, call_item: &str) -> Result<Retrieved, SideError> {
    let items = terminal.get("output").and_then(Value::as_array);
    let items = items
        .filter(|items| items.len() <= MAX_ITEMS)
        .ok_or_else(|| invalid_response("side request output is missing or over its bound"))?;
    let mut retrieved = Retrieved {
        exchanges: 1,
        ..Retrieved::default()
    };
    let mut failed = false;
    for item in items {
        let kind = str_at(item, "/type");
        // xAI reports its X search as `custom_tool_call` items named after
        // the server-side X tool it ran; their citations are on the message.
        let x_tool = kind == "custom_tool_call"
            && call_item == "x_search_call"
            && str_at(item, "/name").starts_with("x_");
        match kind {
            "reasoning" => {}
            "message" if str_at(item, "/role") != "assistant" => {
                return Err(invalid_response(
                    "side request message was not the assistant's",
                ));
            }
            "message" => {
                for part in item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    match str_at(part, "/type") {
                        "output_text" => retrieved.text.push_str(str_at(part, "/text")),
                        "refusal" => return Err(rejected("the provider refused the side request")),
                        other => return Err(unexpected("message part", other)),
                    }
                    let annotations = part.get("annotations").and_then(Value::as_array);
                    let annotations = annotations.into_iter().flatten();
                    let urls = annotations.filter(|a| str_at(a, "/type") == "url_citation");
                    urls.for_each(|annotation| retrieved.cite(annotation));
                }
            }
            _ if kind == call_item || x_tool => {
                let found = item.pointer("/action/sources").and_then(Value::as_array);
                found
                    .into_iter()
                    .flatten()
                    .for_each(|source| retrieved.cite(source));
                retrieved.usage.hosted_requests += 1;
                failed |= str_at(item, "/status") == "failed";
            }
            other => return Err(unexpected("item", other)),
        }
    }
    if retrieved.text.trim().is_empty() && failed {
        let message = format!("the provider's retrieval failed ({call_item} failed)");
        return Err(rejected(message));
    }
    retrieved.usage.input_tokens = u64_at(terminal, "/usage/input_tokens");
    retrieved.usage.output_tokens = u64_at(terminal, "/usage/output_tokens");
    Ok(retrieved)
}

/// A Codex search reply: `output` is the answer and `results[]` the
/// sources; `encrypted_output` is dropped and never retained.
fn decode_codex_search(body: &[u8]) -> Result<Retrieved, SideError> {
    let grammar = || invalid_response("the search response broke its grammar");
    let Ok(Value::Object(response)) = serde_json::from_slice::<Value>(body) else {
        return Err(grammar());
    };
    let mut retrieved = Retrieved {
        exchanges: 1,
        ..Retrieved::default()
    };
    retrieved.usage.hosted_requests = 1;
    match response.get("output") {
        Some(Value::String(text)) => retrieved.text.clone_from(text),
        None | Some(Value::Null) => {}
        Some(_) => return Err(grammar()),
    }
    let results = match response.get("results") {
        Some(Value::Array(results)) if results.len() <= 64 => results.as_slice(),
        None | Some(Value::Null) => &[],
        Some(_) => return Err(grammar()),
    };
    for result in results {
        if str_at(result, "/url").is_empty() {
            return Err(grammar());
        }
        retrieved.cite(result);
    }
    if retrieved.text.trim().is_empty() && retrieved.sources.is_empty() {
        return Err(rejected("the provider's search returned nothing"));
    }
    Ok(retrieved)
}

/// The images endpoint shape a route uses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageFlavor {
    /// `OpenAI` API `/v1/images/*`: edits name inputs in `images[].image_url`.
    OpenAi,
    /// Codex `<backend>/images/*`: the `OpenAI` body, at most five inputs.
    Codex,
    /// xAI API `/v1/images/*`: `b64_json`, one input in `image`, no size.
    Xai,
}

impl ImageFlavor {
    #[must_use]
    pub const fn takes_size(self) -> bool {
        matches!(self, Self::OpenAi | Self::Codex)
    }

    /// Most input images one edit may name.
    #[must_use]
    pub const fn max_edit_images(self) -> usize {
        match self {
            Self::OpenAi => 16,
            Self::Codex => 5,
            Self::Xai => 1,
        }
    }
}

/// One input image of an edit: `image/png`, `image/jpeg` or `image/webp`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageSource {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// One generation, or one edit when it names input images.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageRequest {
    pub model: String,
    pub flavor: ImageFlavor,
    pub prompt: String,
    /// `WIDTHxHEIGHT` or `auto`.
    pub size: Option<String>,
    /// Input images; empty for a generation.
    pub edit_from: Vec<ImageSource>,
}

impl ImageRequest {
    fn path(&self) -> &'static str {
        match (self.flavor, self.edit_from.is_empty()) {
            (ImageFlavor::Codex, true) => "/backend-api/codex/images/generations",
            (ImageFlavor::Codex, false) => "/backend-api/codex/images/edits",
            (_, true) => "/v1/images/generations",
            (_, false) => "/v1/images/edits",
        }
    }

    /// The exact body; refuses a size or input count the route does not take.
    pub fn body(&self) -> Result<Vec<u8>, SideError> {
        let (max, xai) = (
            self.flavor.max_edit_images(),
            self.flavor == ImageFlavor::Xai,
        );
        if self.size.is_some() && xai {
            return Err(invalid_request(
                "this route's images endpoint takes no size",
            ));
        }
        if self.edit_from.len() > max {
            return Err(invalid_request(format!(
                "this route edits at most {max} input images"
            )));
        }
        let data_url = |image: &ImageSource| {
            let data = STANDARD.encode(&image.bytes);
            format!("data:{};base64,{data}", image.media_type)
        };
        let mut body = json!({"model": self.model, "prompt": self.prompt, "n": 1});
        if let Some(size) = &self.size {
            body["size"] = json!(size);
        }
        if xai {
            body["response_format"] = json!("b64_json");
            if let Some(image) = self.edit_from.first() {
                body["image"] = json!({"type": "image_url", "url": data_url(image)});
            }
        } else if !self.edit_from.is_empty() {
            let images = self.edit_from.iter();
            body["images"] = images
                .map(|image| json!({"image_url": data_url(image)}))
                .collect();
        }
        json_bytes(&body)
    }
}

/// The image bytes of a successful images reply: exactly one inline base64
/// image, at most 16 MiB; a URL-only image is refused.
fn decode_image(body: &[u8]) -> Result<Vec<u8>, SideError> {
    let value = serde_json::from_slice::<Value>(body)
        .map_err(|_| invalid_response("the images response is not JSON"))?;
    let Some([image]) = value
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return Err(invalid_response(
            "the images response does not carry exactly one image",
        ));
    };
    let encoded = match (image.get("b64_json"), image.get("url")) {
        (Some(Value::String(encoded)), _) => encoded.as_str(),
        (_, Some(Value::String(url))) => url
            .strip_prefix("data:")
            .and_then(|rest| rest.split_once(";base64,"))
            .map(|(_, encoded)| encoded)
            .ok_or_else(|| invalid_response("the provider returned an image URL, not its bytes"))?,
        _ => return Err(invalid_response("the images response carries no image")),
    };
    if encoded.len() / 4 * 3 > MAX_IMAGE_BYTES {
        return Err(invalid_response("the generated image exceeds 16 MiB"));
    }
    let bytes = STANDARD.decode(encoded);
    let bytes = bytes.map_err(|_| invalid_response("the generated image is not valid base64"))?;
    if bytes.is_empty() {
        return Err(invalid_response("the generated image is empty"));
    }
    Ok(bytes)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[allow(
    clippy::needless_pass_by_value,
    clippy::unwrap_used,
    reason = "unit test fixtures and assertions"
)]
mod tests {
    use super::*;

    const PROMPT: &str = "Search the web for: q. Answer concisely and cite sources.";

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|item| (*item).to_owned()).collect()
    }

    fn web(allowed: &[&str], blocked: &[&str]) -> Query {
        Query::WebSearch {
            query: "q".to_owned(),
            allowed_domains: strings(allowed),
            blocked_domains: strings(blocked),
            max_uses: 3,
        }
    }

    fn posts() -> Query {
        Query::PostSearch {
            query: "q".to_owned(),
            handles: strings(&["h"]),
            from_date: Some("2026-01-01".to_owned()),
            to_date: None,
        }
    }

    fn fetch() -> Query {
        let (url, prompt) = ("https://x.test/a".to_owned(), Some("p".to_owned()));
        Query::PageFetch { url, prompt }
    }

    fn retrieval(hosted: Hosted, query: Query) -> RetrievalRequest {
        RetrievalRequest {
            model: "m".to_owned(),
            hosted,
            query,
        }
    }

    fn messages_hosted() -> Hosted {
        let metadata = Some(json!({"user_id": "u"}));
        Hosted::Messages {
            system: strings(&["S"]),
            metadata,
            effort: Some("low"),
        }
    }

    fn text(request: &RetrievalRequest, paused: &[Value]) -> String {
        String::from_utf8(request.body(paused).unwrap()).unwrap()
    }

    #[test]
    fn retrieval_bodies_keep_the_old_wire_bytes() {
        let messages = retrieval(messages_hosted(), web(&["a.com"], &["b.com"]));
        let paused = [json!({"type": "text", "text": "x"})];
        assert_eq!(
            text(&messages, &paused),
            format!(
                r#"{{"model":"m","max_tokens":4096,"system":[{{"text":"S","type":"text"}}],"messages":[{{"content":[{{"text":"{PROMPT}","type":"text"}}],"role":"user"}},{{"content":[{{"text":"x","type":"text"}}],"role":"assistant"}}],"tools":[{{"allowed_callers":["direct"],"allowed_domains":["a.com"],"blocked_domains":["b.com"],"max_uses":3,"name":"web_search","type":"web_search_20260318"}}],"thinking":{{"type":"adaptive"}},"output_config":{{"effort":"low"}},"metadata":{{"user_id":"u"}},"stream":true}}"#
            )
        );
        let openai = retrieval(Hosted::OpenAi(None), web(&["a.com"], &[]));
        assert_eq!(
            text(&openai, &[]),
            format!(
                r#"{{"model":"m","input":[{{"content":[{{"text":"{PROMPT}","type":"input_text"}}],"role":"user","type":"message"}}],"tools":[{{"filters":{{"allowed_domains":["a.com"]}},"search_context_size":"medium","type":"web_search"}}],"tool_choice":"required","include":["web_search_call.action.sources"],"max_output_tokens":4096,"store":false,"stream":true}}"#
            )
        );
        let xai = retrieval(Hosted::Xai(Some("low")), posts());
        assert_eq!(
            text(&xai, &[]),
            r#"{"model":"m","input":[{"content":[{"text":"Search X posts for: q. Answer concisely and cite sources.","type":"input_text"}],"role":"user","type":"message"}],"tools":[{"allowed_x_handles":["h"],"from_date":"2026-01-01","type":"x_search"}],"tool_choice":"required","reasoning":{"effort":"low"},"max_output_tokens":4096,"store":false,"stream":true}"#
        );
        let codex = retrieval(
            Hosted::CodexSearch("req-1".to_owned()),
            web(&["a.com"], &[]),
        );
        assert_eq!(
            text(&codex, &[]),
            r#"{"commands":{"search_query":[{"domains":["a.com"],"q":"q"}]},"id":"req-1","input":[{"content":[{"text":"q","type":"input_text"}],"role":"user","type":"message"}],"max_output_tokens":4096,"model":"m"}"#
        );
        let page = retrieval(
            Hosted::Messages {
                system: vec![],
                metadata: None,
                effort: None,
            },
            fetch(),
        );
        assert_eq!(
            text(&page, &[]),
            r#"{"model":"m","max_tokens":4096,"messages":[{"content":[{"text":"Fetch https://x.test/a and answer: p. Answer concisely and cite sources.","type":"text"}],"role":"user"}],"tools":[{"allowed_callers":["direct"],"citations":{"enabled":true},"max_content_tokens":20000,"max_uses":1,"name":"web_fetch","type":"web_fetch_20260318"}],"stream":true}"#
        );
        let xai_web = retrieval(Hosted::Xai(None), web(&[], &["b.com"]));
        assert!(
            text(&xai_web, &[])
                .contains(r#""tools":[{"excluded_domains":["b.com"],"type":"web_search"}]"#)
        );
    }

    #[test]
    fn a_facility_refuses_queries_it_cannot_express() {
        let refused = [
            retrieval(Hosted::OpenAi(None), web(&[], &["b.com"])),
            retrieval(Hosted::Xai(None), web(&["a.com"], &["b.com"])),
            retrieval(Hosted::OpenAi(None), posts()),
            retrieval(Hosted::Xai(None), fetch()),
            retrieval(messages_hosted(), posts()),
            retrieval(Hosted::CodexSearch("r".to_owned()), web(&[], &["b.com"])),
            retrieval(Hosted::CodexSearch("r".to_owned()), fetch()),
        ];
        for request in refused {
            let error = request.body(&[]).unwrap_err();
            assert_eq!(error.kind, SideErrorKind::InvalidRequest, "{request:?}");
        }
    }

    #[test]
    fn only_allowlisted_bodies_are_cost_only() {
        let requests = [
            retrieval(messages_hosted(), web(&["a.com"], &["b.com"])),
            retrieval(
                Hosted::Messages {
                    system: vec![],
                    metadata: None,
                    effort: None,
                },
                fetch(),
            ),
            retrieval(Hosted::OpenAi(Some("low")), web(&["a.com"], &[])),
            retrieval(Hosted::Xai(None), posts()),
            retrieval(Hosted::CodexSearch("r".to_owned()), web(&["a.com"], &[])),
        ];
        let effect = |request: &RetrievalRequest, body: &Value| {
            request.classify(&serde_json::to_vec(body).unwrap()) == ReplaySafety::ServerEffect
        };
        for request in &requests {
            let body: Value = serde_json::from_slice(&request.body(&[]).unwrap()).unwrap();
            assert!(!effect(request, &body), "{request:?}");
            let mut extra = body.clone();
            extra["service_tier"] = json!("priority");
            assert!(effect(request, &extra), "{request:?}");
            if body.get("tools").is_some() {
                let mut two = body.clone();
                two["tools"] = json!([body["tools"][0], body["tools"][0]]);
                assert!(effect(request, &two));
                let mut member = body.clone();
                member["tools"][0]["user_location"] = json!({"type": "approximate"});
                assert!(effect(request, &member));
                let mut kind = body.clone();
                kind["tools"][0]["type"] = json!("code_execution_20250825");
                assert!(effect(request, &kind));
            }
        }
        let mut stored: Value = serde_json::from_slice(&requests[2].body(&[]).unwrap()).unwrap();
        stored["store"] = json!(true);
        assert!(effect(&requests[2], &stored));
        let mut callers: Value = serde_json::from_slice(&requests[0].body(&[]).unwrap()).unwrap();
        callers["tools"][0]["allowed_callers"] = json!(["code_execution_20250825"]);
        assert!(effect(&requests[0], &callers));
        let mut open: Value = serde_json::from_slice(&requests[4].body(&[]).unwrap()).unwrap();
        open["commands"]["open_page"] = json!([{"url": "https://x.test"}]);
        assert!(effect(&requests[4], &open));
        assert_eq!(requests[0].classify(b"{"), ReplaySafety::ServerEffect);
    }

    fn sse(events: &[Value]) -> String {
        let frame = |event: &Value| format!("event: {}\ndata: {event}\n\n", str_at(event, "/type"));
        events.iter().map(frame).collect()
    }

    fn collect(grammar: Grammar, events: &[Value]) -> Result<Received, Attempt> {
        let mut collector = Collector::Sse(SseDecoder::new(SSE_LIMITS), Box::new(grammar));
        for chunk in sse(events).as_bytes().chunks(7) {
            collector.push(chunk)?;
        }
        collector.finish(false)
    }

    /// Whether a failed collection may be replayed, and its class.
    fn failure(result: Result<Received, Attempt>) -> (bool, SideErrorKind) {
        match result {
            Err(Attempt::Retry(FailurePoint::MidStream, None, error)) => (true, error.kind),
            Err(Attempt::Fatal(error)) => (false, error.kind),
            _ => panic!("expected a failed collection"),
        }
    }

    fn block(index: usize, block: Value) -> Value {
        json!({"type": "content_block_start", "index": index, "content_block": block})
    }

    fn delta(index: usize, delta: Value) -> Value {
        json!({"type": "content_block_delta", "index": index, "delta": delta})
    }

    fn stop(index: usize) -> Value {
        json!({"type": "content_block_stop", "index": index})
    }

    fn searched_turn() -> Vec<Value> {
        let usage = json!({"input_tokens": 10, "output_tokens": 1});
        let result = json!([
            {"type": "web_search_result", "url": "https://a.test/1", "title": "A"},
            {"type": "web_search_result", "url": "https://a.test/1", "title": "again"},
        ]);
        let citation =
            json!({"type": "web_search_result_location", "url": "https://b.test", "title": "B"});
        vec![
            json!({"type": "message_start", "message": {"usage": usage}}),
            block(0, json!({"type": "text", "text": ""})),
            delta(0, json!({"type": "text_delta", "text": "Let me search."})),
            stop(0),
            block(
                1,
                json!({"type": "server_tool_use", "id": "srv_1", "name": "web_search", "input": {}}),
            ),
            delta(
                1,
                json!({"type": "input_json_delta", "partial_json": "{\"query\":"}),
            ),
            delta(
                1,
                json!({"type": "input_json_delta", "partial_json": "\"q\"}"}),
            ),
            stop(1),
            block(
                2,
                json!({"type": "web_search_tool_result", "tool_use_id": "srv_1", "content": result}),
            ),
            stop(2),
            block(3, json!({"type": "text", "text": ""})),
            delta(3, json!({"type": "text_delta", "text": "Answer "})),
            delta(3, json!({"type": "citations_delta", "citation": citation})),
            delta(3, json!({"type": "text_delta", "text": "here."})),
            stop(3),
            json!({"type": "ping"}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 20, "server_tool_use": {"web_search_requests": 1}}}),
            json!({"type": "message_stop"}),
        ]
    }

    #[test]
    fn a_fragmented_messages_turn_keeps_its_blocks_and_answers_after_the_last_result() {
        let Ok(Received::Messages(stop, blocks, usage)) = collect(
            Grammar::Messages(MessagesStream::default()),
            &searched_turn(),
        ) else {
            panic!("the turn should complete");
        };
        assert_eq!(stop, "end_turn");
        assert_eq!(blocks[1]["input"], json!({"query": "q"}));
        assert_eq!(blocks[3]["citations"][0]["url"], "https://b.test");
        let retrieved = assemble_messages(&blocks, usage, 2).unwrap();
        assert_eq!(retrieved.text, "Answer here.");
        let urls: Vec<_> = retrieved.sources.iter().map(|s| s.url.as_str()).collect();
        assert_eq!(urls, ["https://a.test/1", "https://b.test"]);
        assert_eq!(retrieved.sources[0].title.as_deref(), Some("A"));
        let usage = SideUsage {
            input_tokens: 10,
            output_tokens: 20,
            hosted_requests: 1,
        };
        assert_eq!((retrieved.usage, retrieved.exchanges), (usage, 2));
    }

    #[test]
    fn chat_requires_one_choice_and_a_final_done() {
        let choice = json!({"index":0,"delta":{"content":"ok"},"finish_reason":"stop"});
        let mut grammar = Grammar::Chat(ChatStream::default());
        assert!(grammar.event(None, "[DONE]").is_err());
        for choices in [json!([choice, choice]), json!([{"index":1}])] {
            assert!(
                grammar
                    .event(None, &json!({"choices":choices}).to_string())
                    .is_err()
            );
        }
        let chunk = json!({"choices":[choice]});
        assert_eq!(
            failure(collect(
                Grammar::Chat(ChatStream::default()),
                std::slice::from_ref(&chunk)
            )),
            (true, SideErrorKind::Unavailable)
        );
        assert!(grammar.event(None, &chunk.to_string()).is_ok());
        assert!(grammar.event(None, &chunk.to_string()).is_err());
        assert!(grammar.event(None, "[DONE]").is_ok());
        assert!(grammar.event(None, "[DONE]").is_err());
    }

    #[test]
    fn messages_check_the_offered_tool_and_paused_ids() {
        let events = searched_turn();
        let prior = [json!({"type":"server_tool_use","id":"srv_1"})];
        for stream in [
            MessagesStream::continuation(&[], true, false),
            MessagesStream::continuation(&prior, false, false),
        ] {
            assert_eq!(
                failure(collect(Grammar::Messages(stream), &events)),
                (false, SideErrorKind::InvalidResponse)
            );
        }
        let mut wrong_index = events;
        wrong_index[3] = stop(1);
        assert_eq!(
            failure(collect(
                Grammar::Messages(MessagesStream::default()),
                &wrong_index
            )),
            (false, SideErrorKind::InvalidResponse)
        );
    }

    #[test]
    fn a_broken_messages_turn_is_replayable_only_when_truncated_or_overloaded() {
        let messages = || Grammar::Messages(MessagesStream::default());
        let turn = searched_turn();
        let truncated = failure(collect(messages(), &turn[..turn.len() - 1]));
        assert_eq!(truncated, (true, SideErrorKind::Unavailable));
        let mut overloaded = turn[..3].to_vec();
        overloaded.push(json!({"type": "error", "error": {"type": "overloaded_error"}}));
        assert_eq!(
            failure(collect(messages(), &overloaded)),
            (true, SideErrorKind::Unavailable)
        );
        let mut unoffered = turn[..1].to_vec();
        unoffered.push(block(
            0,
            json!({"type": "server_tool_use", "id": "s", "name": "code_execution"}),
        ));
        assert_eq!(
            failure(collect(messages(), &unoffered)),
            (false, SideErrorKind::InvalidResponse)
        );
        let mut thinking = turn[..1].to_vec();
        thinking.push(block(0, json!({"type": "thinking", "thinking": ""})));
        assert_eq!(
            failure(collect(messages(), &thinking)),
            (false, SideErrorKind::InvalidResponse)
        );
        let allowed = Grammar::Messages(MessagesStream {
            thinking: true,
            ..MessagesStream::default()
        });
        let mut signed = thinking.clone();
        signed.extend([
            delta(0, json!({"type": "signature_delta", "signature": "sig"})),
            stop(0),
        ]);
        signed.extend(turn[turn.len() - 2..].iter().cloned());
        let Ok(Received::Messages(_, blocks, _)) = collect(allowed, &signed) else {
            panic!("requested thinking is admitted");
        };
        assert_eq!(
            blocks[0],
            json!({"type": "thinking", "thinking": "", "signature": "sig"})
        );
    }

    #[test]
    fn a_failed_tool_without_an_answer_is_a_refusal() {
        let failed = [json!({"type": "web_fetch_tool_result",
            "content": {"type": "web_fetch_tool_error", "error_code": "url_not_accessible"}})];
        let error = assemble_messages(&failed, SideUsage::default(), 1).unwrap_err();
        assert_eq!(error.kind, SideErrorKind::Rejected);
        assert!(
            error.message.as_str().contains("url_not_accessible"),
            "{error}"
        );
    }

    fn completed(output: Value) -> Value {
        let usage = json!({"input_tokens": 7, "output_tokens": 9});
        json!({"type": "response.completed", "response": {"output": output, "usage": usage}})
    }

    #[test]
    fn a_responses_retrieval_reads_its_terminal_object() {
        let source = json!({"type": "url", "url": "https://a.test", "title": "A"});
        let annotation = json!({"type": "url_citation", "url": "https://b.test", "title": "B"});
        let output = json!([
            {"type": "reasoning", "summary": []},
            {"type": "web_search_call", "status": "completed", "action": {"sources": [source]}},
            {"type": "message", "role": "assistant", "content": [
                {"type": "output_text", "text": "Answer.", "annotations": [annotation]}]},
        ]);
        let events = [
            json!({"type": "response.created", "sequence_number": 9}),
            json!({"type": "response.output_text.delta", "delta": "Ans"}),
            completed(output),
        ];
        let Ok(Received::Terminal(terminal)) = collect(Grammar::Responses(None), &events) else {
            panic!("the stream should complete");
        };
        let retrieved = assemble_responses(&terminal, "web_search_call").unwrap();
        assert_eq!(retrieved.text, "Answer.");
        let urls: Vec<_> = retrieved.sources.iter().map(|s| s.url.as_str()).collect();
        assert_eq!(urls, ["https://a.test", "https://b.test"]);
        let usage = SideUsage {
            input_tokens: 7,
            output_tokens: 9,
            hosted_requests: 1,
        };
        assert_eq!(retrieved.usage, usage);

        // xAI names its X tool calls after the server tool it ran.
        let x =
            json!([{"type": "custom_tool_call", "name": "x_keyword_search", "status": "failed"}]);
        let error = assemble_responses(&completed(x)["response"], "x_search_call").unwrap_err();
        assert_eq!(error.kind, SideErrorKind::Rejected);
        let other = json!([{"type": "code_interpreter_call"}]);
        let error = assemble_responses(&completed(other)["response"], "web_search_call");
        assert_eq!(error.unwrap_err().kind, SideErrorKind::InvalidResponse);
    }

    #[test]
    fn a_responses_stream_fails_by_its_provider_code() {
        let responses = || Grammar::Responses(None);
        let server =
            json!({"type": "response.failed", "response": {"error": {"code": "server_error"}}});
        assert_eq!(
            failure(collect(responses(), &[server])),
            (true, SideErrorKind::Unavailable)
        );
        let policy = json!({"type": "error", "error": {"code": "invalid_prompt"}});
        assert_eq!(
            failure(collect(responses(), &[policy])),
            (false, SideErrorKind::Rejected)
        );
        let cut = [json!({"type": "response.created"})];
        assert_eq!(
            failure(collect(responses(), &cut)),
            (true, SideErrorKind::Unavailable)
        );
        let filtered = json!({"type": "response.incomplete",
            "response": {"output": [], "incomplete_details": {"reason": "content_filter"}}});
        assert_eq!(
            failure(collect(responses(), &[filtered])),
            (false, SideErrorKind::Rejected)
        );
        let late = [
            completed(json!([])),
            json!({"type": "response.output_text.delta"}),
        ];
        assert_eq!(
            failure(collect(responses(), &late)),
            (false, SideErrorKind::InvalidResponse)
        );
    }

    #[test]
    fn a_codex_search_drops_its_encrypted_output() {
        let body = br#"{"output":"Found.","encrypted_output":"secret","results":[{"url":"https://a.test","title":"A"},{"url":"https://a.test"}]}"#;
        let retrieved = decode_codex_search(body).unwrap();
        assert_eq!(retrieved.text, "Found.");
        assert_eq!(retrieved.sources.len(), 1);
        assert!(!format!("{retrieved:?}").contains("secret"));
        let refused = [
            &br#"{"output":""}"#[..],
            br#"{"results":[{"title":"t"}]}"#,
            b"[]",
            b"{",
        ];
        for body in refused {
            assert!(decode_codex_search(body).is_err());
        }
    }

    #[test]
    fn image_bodies_and_replies_follow_the_flavor() {
        let source = ImageSource {
            media_type: "image/png".to_owned(),
            bytes: vec![1, 2],
        };
        let request = |flavor, size: Option<&str>, edit_from: Vec<ImageSource>| ImageRequest {
            model: "img".to_owned(),
            flavor,
            prompt: "cat".to_owned(),
            size: size.map(str::to_owned),
            edit_from,
        };
        let openai = request(ImageFlavor::OpenAi, Some("1024x1024"), vec![source.clone()]);
        assert_eq!(openai.path(), "/v1/images/edits");
        assert_eq!(
            String::from_utf8(openai.body().unwrap()).unwrap(),
            r#"{"images":[{"image_url":"data:image/png;base64,AQI="}],"model":"img","n":1,"prompt":"cat","size":"1024x1024"}"#
        );
        let xai = request(ImageFlavor::Xai, None, vec![source.clone()]);
        assert_eq!(
            String::from_utf8(xai.body().unwrap()).unwrap(),
            r#"{"image":{"type":"image_url","url":"data:image/png;base64,AQI="},"model":"img","n":1,"prompt":"cat","response_format":"b64_json"}"#
        );
        let codex = request(ImageFlavor::Codex, None, vec![]);
        assert_eq!(codex.path(), "/backend-api/codex/images/generations");
        assert!(
            request(ImageFlavor::Xai, Some("auto"), vec![])
                .body()
                .is_err()
        );
        assert!(
            request(ImageFlavor::Codex, None, vec![source; 6])
                .body()
                .is_err()
        );

        assert_eq!(
            decode_image(br#"{"data":[{"b64_json":"AQI="}]}"#).unwrap(),
            [1, 2]
        );
        let data_url = br#"{"data":[{"url":"data:image/png;base64,AQI="}]}"#;
        assert_eq!(decode_image(data_url).unwrap(), [1, 2]);
        for body in [
            &br#"{"data":[{"url":"https://cdn.test/a.png"}]}"#[..],
            br#"{"data":[{"b64_json":"AQI="},{"b64_json":"AQI="}]}"#,
            br#"{"data":[{"b64_json":""}]}"#,
            br#"{"data":[{"b64_json":"!!"}]}"#,
        ] {
            assert_eq!(
                decode_image(body).unwrap_err().kind,
                SideErrorKind::InvalidResponse
            );
        }
    }

    #[test]
    fn provider_errors_stay_bounded_and_wrapped_overloads_are_recognized() {
        let long = format!(
            r#"{{"error":{{"type":"invalid_request_error","message":"{}"}}}}"#,
            "x ".repeat(400)
        );
        let error = status_error(400, 400, long.as_bytes());
        assert_eq!(error.kind, SideErrorKind::Rejected);
        assert!(error.message.as_str().len() < 400, "{error}");
        assert!(
            error
                .message
                .as_str()
                .contains("invalid_request_error: x x")
        );
        let wrapped = br#"{"error":{"type":"authentication_error","message":"authentication failed (status=503): Too many concurrent requests"}}"#;
        assert!(crate::dispatch::errors::wraps_upstream_overload(wrapped));
        assert!(!crate::dispatch::errors::wraps_upstream_overload(
            br#"{"error":{"type":"authentication_error","message":"bad token"}}"#
        ));
        assert_eq!(
            status_error(401, 503, wrapped).kind,
            SideErrorKind::Unavailable
        );
        assert_eq!(bounded_line("é é", 2), "é...");
    }

    #[cfg(feature = "openai")]
    mod exchange {
        use std::sync::{Arc, Mutex};

        use super::*;
        use crate::auth::CredentialGeneration;
        use crate::auth::custody::{
            AccountFacts, CredentialCustodian, CredentialField, CustodyFuture, CustodySlot,
            CustodyStatus, ExpectedFence, IdentityDigest, KeyHeaderForm, PinPath, PinQuery,
            RefreshRequest, UpstreamPin,
        };
        use crate::registry::{
            AuthSpec, CacheKey, ChatCompat, Compat, ReasoningField, RecordSpec, RouteHooks,
        };
        use crate::test_http::{http_response, response, serve};

        /// One Ready credential whose refresh after a rejection moves to
        /// generation 2.
        struct Custodian(Mutex<u64>);

        fn facts(generation: u64) -> AccountFacts {
            let mut facts = AccountFacts::signed_out(CustodySlot::new("side").unwrap());
            facts.status = CustodyStatus::Ready;
            facts.generation = Some(CredentialGeneration::new(generation).unwrap());
            facts.account_binding = Some(IdentityDigest::from_bytes([7; 32]));
            facts
        }

        impl CredentialCustodian for Custodian {
            fn facts<'a>(&'a self, _: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
                let facts = facts(*self.0.lock().unwrap());
                Box::pin(async move { Ok(facts) })
            }

            fn refresh<'a>(
                &'a self,
                _: &'a CustodySlot,
                request: RefreshRequest,
            ) -> CustodyFuture<'a, AccountFacts> {
                let mut generation = self.0.lock().unwrap();
                if matches!(request, RefreshRequest::AfterRejection { .. }) {
                    *generation = 2;
                }
                let facts = facts(*generation);
                Box::pin(async move { Ok(facts) })
            }

            fn fields<'a>(
                &'a self,
                _: &'a CustodySlot,
                expected: &'a ExpectedFence,
            ) -> CustodyFuture<'a, CredentialFields> {
                let generation = *self.0.lock().unwrap();
                let checked = facts(generation).check_fence(expected);
                let token = format!("token-{generation}");
                Box::pin(async move {
                    checked?;
                    let mut fields = CredentialFields::new();
                    fields.push("authorization", CredentialField::bearer(token.as_bytes()));
                    Ok(fields)
                })
            }
        }

        fn spec(origin: &Origin, path: &'static str, hooks: RouteHooks) -> &'static RouteSpec {
            let origin = format!("https://{}", origin.binding_authority()).leak();
            let pins = vec![UpstreamPin {
                origin,
                method: "POST",
                path: PinPath::Exact(path),
                query: PinQuery::None,
                credential_headers: &["authorization"],
                pool_inference: false,
            }];
            let compat = ChatCompat {
                output_limit_field: "max_tokens",
                exact_reasoning_replay: false,
                reasoning_field: ReasoningField::Reasoning,
                disabled_reasoning_enabled_false: false,
                tool_choice_none_omits_tools: false,
                tool_choice_auto_uses_default: false,
                tool_strict: false,
                prompt_cache: CacheKey::None,
            };
            Box::leak(Box::new(RouteSpec {
                route: "side-test",
                protocol: "side-test",
                account_kind: "side",
                origin,
                path,
                auth: AuthSpec::ApiKey {
                    header: KeyHeaderForm::Bearer,
                },
                pins: pins.leak(),
                compat: Compat::Chat(compat),
                hooks,
                record: RecordSpec {
                    family: "side",
                    lowering_revision: "1",
                    projection_revision: "1",
                    accounting_revision: "1",
                    wire_domain: b"side",
                    output_field: "max_output_tokens",
                    image_maximum: None,
                    missing_measurement: None,
                },
                review_due_unix: 0,
            }))
        }

        async fn route(
            path: &'static str,
            replies: Vec<Vec<u8>>,
            hooks: RouteHooks,
        ) -> (SideRoute, ServedRequests) {
            let (client, origin, server) = serve(replies).await;
            let custodian = Arc::new(Custodian(Mutex::new(1)));
            let guard = DispatchGuard::new(custodian, CustodySlot::new("side").unwrap(), None);
            let route = SideRoute::new(
                spec(&origin, path, hooks),
                origin,
                client,
                &RouteTransport::direct(),
                guard,
            )
            .with_limits(Duration::from_secs(10), Some(Jitter::SHORTEST));
            (route, server)
        }

        type ServedRequests = tokio::task::JoinHandle<Vec<String>>;

        fn stream(output: Value) -> Vec<u8> {
            response(
                "200 OK",
                "text/event-stream",
                sse(&[completed(output)]).as_bytes(),
                "",
            )
        }

        #[tokio::test]
        async fn terminal_vetoes_and_the_fourth_send_stop_retrieval() {
            let limited = "429 Too Many Requests";
            let unauthorized = "401 Unauthorized";
            for (status, body, header, count, code) in [
                (
                    limited,
                    r#"{"error":{"code":"insufficient_quota"}}"#,
                    "",
                    1,
                    429,
                ),
                (limited, r#"{"error":{"code":"cyber_policy"}}"#, "", 1, 429),
                (
                    limited,
                    r#"{"error":"refused","code":"cyber_policy"}"#,
                    "",
                    1,
                    429,
                ),
                (
                    limited,
                    r#"{"error":"refused","type":"cyber_safety_violation"}"#,
                    "",
                    1,
                    429,
                ),
                (
                    limited,
                    r#"{"error":{},"code":"insufficient_quota"}"#,
                    "",
                    1,
                    429,
                ),
                (
                    limited,
                    r#"{"error":"refused","type":"quota_exceeded"}"#,
                    "",
                    1,
                    429,
                ),
                (
                    limited,
                    r#"{"error":{"type":"cyber_safety_violation"}}"#,
                    "",
                    1,
                    429,
                ),
                (unauthorized, "{}", "x-should-retry: false\r\n", 1, 401),
                (unauthorized, "{}", "", 4, 401),
            ] {
                let mut replies =
                    vec![
                        response(limited, "application/json", b"{}", "Retry-After: 0\r\n");
                        count - 1
                    ];
                replies.push(response(
                    status,
                    "application/json",
                    body.as_bytes(),
                    header,
                ));
                let (route, server) = route("/v1/responses", replies, RouteHooks::NONE).await;
                let request = retrieval(Hosted::OpenAi(None), web(&[], &[]));
                let error = route
                    .retrieve(&request, &CancellationToken::new())
                    .await
                    .unwrap_err();
                assert_eq!((error.status, error.physical as usize), (Some(code), count));
                assert_eq!(server.await.unwrap().len(), count);
            }
        }

        #[tokio::test]
        async fn a_retrieval_retries_a_rate_limit_and_refreshes_once_after_a_401() {
            let answer = json!([{"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "Answer."}]}]);
            let replies = vec![
                response(
                    "429 Too Many Requests",
                    "application/json",
                    b"{}",
                    "Retry-After: 0\r\n",
                ),
                http_response("401 Unauthorized", br#"{"error":{"message":"expired"}}"#),
                stream(answer),
            ];
            let (route, server) = route("/v1/responses", replies, RouteHooks::NONE).await;
            let request = retrieval(Hosted::OpenAi(None), web(&[], &[]));
            let retrieved = route
                .retrieve(&request, &CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(retrieved.text, "Answer.");
            let requests = server.await.unwrap();
            let tokens: Vec<_> = requests
                .iter()
                .map(|r| {
                    r.lines()
                        .find(|l| l.starts_with("authorization:"))
                        .unwrap_or_default()
                })
                .collect();
            assert_eq!(
                tokens,
                [
                    "authorization: Bearer token-1",
                    "authorization: Bearer token-1",
                    "authorization: Bearer token-2"
                ]
            );
            let body = requests[2].split("\r\n\r\n").nth(1).unwrap();
            assert_eq!(body.as_bytes(), request.body(&[]).unwrap());
        }

        /// An opted-in route retries a 401 wrapping an upstream overload as
        /// that 503, with the same token: no refresh is claimed.
        #[tokio::test]
        async fn a_wrapped_overload_retries_without_a_refresh() {
            let answer = json!([{"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "Answer."}]}]);
            let replies = vec![
                response(
                    "401 Unauthorized",
                    "application/json",
                    br#"{"error":{"type":"authentication_error","message":"authentication failed (status=503): Too many concurrent requests"}}"#,
                    "Retry-After: 0\r\n",
                ),
                stream(answer),
            ];
            let hooks = RouteHooks {
                wrapped_overload: true,
                ..RouteHooks::NONE
            };
            let (route, server) = route("/v1/responses", replies, hooks).await;
            let request = retrieval(Hosted::OpenAi(None), web(&[], &[]));
            let retrieved = route
                .retrieve(&request, &CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(retrieved.text, "Answer.");
            let requests = server.await.unwrap();
            assert_eq!(requests.len(), 2);
            assert!(
                requests
                    .iter()
                    .all(|r| r.contains("authorization: Bearer token-1"))
            );
        }

        #[tokio::test]
        async fn an_images_request_is_not_replayed_after_a_server_error() {
            let replies = vec![
                http_response(
                    "500 Internal Server Error",
                    br#"{"error":{"message":"boom"}}"#,
                ),
                http_response("200 OK", br#"{"data":[{"b64_json":"AQI="}]}"#),
            ];
            let (route, _server) = route("/v1/images/generations", replies, RouteHooks::NONE).await;
            let request = ImageRequest {
                model: "img".to_owned(),
                flavor: ImageFlavor::OpenAi,
                prompt: "cat".to_owned(),
                size: None,
                edit_from: vec![],
            };
            let error = route
                .image(&request, &CancellationToken::new())
                .await
                .unwrap_err();
            assert_eq!(
                (error.kind, error.status, error.physical),
                (SideErrorKind::Unavailable, Some(500), 1)
            );
        }

        #[tokio::test]
        async fn an_off_pin_path_is_refused_unsent() {
            let (route, _server) = route("/v1/responses", vec![], RouteHooks::NONE).await;
            let request = retrieval(Hosted::CodexSearch("r".to_owned()), web(&[], &[]));
            let error = route
                .retrieve(&request, &CancellationToken::new())
                .await
                .unwrap_err();
            assert_eq!(
                (error.kind, error.physical),
                (SideErrorKind::InvalidRequest, 0)
            );
        }
    }
}
