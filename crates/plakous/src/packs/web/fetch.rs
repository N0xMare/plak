//! `fetch_url`: one Plak-run HTTPS GET of a URL the model chose.
//!
//! Plak itself fetches; no provider is involved. Natively every hop,
//! redirects included, goes through one client whose
//! [`AddressPolicy::public_only`] is checked on the exact address then
//! connected, so a model-chosen URL never reaches loopback, private,
//! link-local or metadata addresses. On wasm32 every hop goes through the
//! host's Fetch port instead, whose outbound must admit public addresses
//! only; the pack itself refuses the reserved names and every non-public
//! literal address before the port sees the hop.

mod content;

use std::sync::Arc;
use std::time::Duration;

#[cfg(target_arch = "wasm32")]
use plakous_model::local_runtime::Instant;
#[cfg(any(test, target_arch = "wasm32"))]
use plakous_model::{HttpBody, HttpRequest, HttpTransport, HttpTransportError};
use plakous_model::{
    ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
};
use plakous_providers::transport::{AddressPolicy, HeaderValue, StatusCode};
#[cfg(not(target_arch = "wasm32"))]
use plakous_providers::transport::{
    Bytes, Client, ErrorKind, ExchangeControl, Failure, HeaderMap, HeaderName, Limits, Method,
    Origin, Request, Response, ResponseBody,
};
use plakous_tools::{
    CodingPresentation, MenuEntry, PassthroughPack, PromptPin, RegisteredToolId, ToolContext,
    ToolExecutor, ToolExecutorId, ToolFuture, ToolInvocation, ToolOutcome, ToolPack,
    ToolRegistration, ToolRuntimeError, ToolRuntimeErrorKind, object_schema,
};
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
use url::Url;

use crate::packs::web::text::PLAKOUS_WEB_FETCH_URL_DESCRIPTION;
use crate::packs::web::{
    MAX_URL_BYTES, SEMANTIC_VERSION, WEB_PROMPT_PINS, invalid, registration_error, require_text,
};

use crate::packs::web::fetch_limits::{
    FetchUrlLimits, MAX_FETCH_MAX_BYTES, MAX_FETCH_REDIRECTS, MAX_INLINE_FETCH_TEXT_BYTES,
};

const TOOL_NAME: &str = "fetch_url";
const ACCEPT: &str =
    "text/markdown, text/html;q=0.9, text/plain;q=0.8, application/json;q=0.5, */*;q=0.1";
/// Conversion walks the HTML tree recursively; it runs on its own thread
/// with this stack, and the tree depth is bounded before the walk.
#[cfg(not(target_arch = "wasm32"))]
const RENDER_STACK_BYTES: usize = 32 * 1024 * 1024;

/// The `fetch_url` tool: one registration, appended after the core menu in
/// every vocabulary under the same name.
#[derive(Clone)]
pub struct FetchUrlPack {
    fetcher: Arc<Fetcher>,
    image_results: bool,
}

impl FetchUrlPack {
    /// Binds `fetch_url` under `limits`, sending `user_agent` on every
    /// request, over a public-only HTTPS client.
    ///
    /// # Errors
    ///
    /// Refuses a user agent that is not a valid header value, and a client
    /// that cannot be built.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(limits: FetchUrlLimits, user_agent: &str) -> Result<Self, ToolRuntimeError> {
        let client = Client::new(Limits::default())
            .map_err(registration_error("fetch_url client could not be built"))?
            .with_address_policy(Some(AddressPolicy::public_only()));
        Self::with_client(client, limits, user_agent)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn with_client(
        client: Client,
        limits: FetchUrlLimits,
        user_agent: &str,
    ) -> Result<Self, ToolRuntimeError> {
        Self::over(Network::Client(client), limits, user_agent)
    }

    /// Binds `fetch_url` under `limits`, sending `user_agent` on every
    /// request, over a host's Fetch `transport`. The transport's outbound
    /// must connect to public addresses only, checking every address a
    /// name resolves to, and must not follow redirects; the pack refuses
    /// the reserved names and every non-public literal address itself.
    ///
    /// # Errors
    ///
    /// Refuses a user agent that is not a valid header value.
    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn over_fetch(
        limits: FetchUrlLimits,
        user_agent: &str,
        transport: Arc<dyn HttpTransport + Send + Sync>,
    ) -> Result<Self, ToolRuntimeError> {
        Self::over(Network::Port(transport), limits, user_agent)
    }

    fn over(
        network: Network,
        limits: FetchUrlLimits,
        user_agent: &str,
    ) -> Result<Self, ToolRuntimeError> {
        let user_agent = HeaderValue::from_str(user_agent)
            .map_err(registration_error("fetch_url user agent is invalid"))?;
        Ok(Self {
            image_results: true,
            fetcher: Arc::new(Fetcher {
                network,
                limits,
                user_agent,
            }),
        })
    }

    /// The configured bounds.
    #[must_use]
    pub fn limits(&self) -> FetchUrlLimits {
        self.fetcher.limits
    }

    /// Restricts image results for a route whose tool-image wire is not admitted.
    /// The bound visual-read fact still gates image input independently.
    #[must_use]
    pub const fn with_image_results(mut self, allowed: bool) -> Self {
        self.image_results = allowed;
        self
    }

    /// The one registration. Its identity names no limit: the bounds change
    /// what a call returns, not what the model is offered.
    fn registration(&self) -> Result<ToolRegistration, ToolRuntimeError> {
        let definition = ToolDefinition::new(
            ToolName::new(TOOL_NAME).map_err(registration_error("fetch_url name is invalid"))?,
            SEMANTIC_VERSION,
            PLAKOUS_WEB_FETCH_URL_DESCRIPTION,
            ToolInputContract::structured(schema())
                .map_err(registration_error("fetch_url schema is invalid"))?,
            ToolOutputContract::portable_model_content(),
            ToolConcurrency::Parallel,
            ToolEffect::ReadOnly,
        )
        .map_err(registration_error("fetch_url definition is invalid"))?;
        Ok(ToolRegistration::new(
            RegisteredToolId::new("plakous.web.fetch_url.v1")
                .map_err(registration_error("fetch_url id is invalid"))?,
            ToolExecutorId::new("plakous.web.fetch_url.executor.v1")
                .map_err(registration_error("fetch_url executor id is invalid"))?,
            crate::packs::web::binding::fetch(self.image_results)
                .map_err(registration_error("fetch_url binding identity is invalid"))?,
            definition,
            Arc::new(FetchUrlTool {
                fetcher: Arc::clone(&self.fetcher),
                image_results: self.image_results,
            }),
        )
        .nested_eligible())
    }
}

impl ToolPack for FetchUrlPack {
    fn id(&self) -> &'static str {
        "plakous.web.fetch_url.v1"
    }

    fn registrations(&self) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        Ok(vec![self.registration()?])
    }

    fn menu(&self, _presentation: CodingPresentation) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
        let name =
            ToolName::new(TOOL_NAME).map_err(registration_error("fetch_url name is invalid"))?;
        PassthroughPack::appended_menu(&[name])
    }

    fn pins(&self) -> &'static [PromptPin] {
        WEB_PROMPT_PINS
    }
}

fn schema() -> Value {
    object_schema(
        json!({
            "url": {"type": "string", "minLength": 8, "maxLength": MAX_URL_BYTES},
            "max_bytes": {"type": "integer", "minimum": 1, "maximum": MAX_FETCH_MAX_BYTES}
        }),
        &["url"],
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    url: String,
    max_bytes: Option<u64>,
}

/// One validated call: the URL to request first and its body cap.
#[derive(Clone, Debug)]
struct Call {
    url: Url,
    max_bytes: usize,
}

impl Call {
    fn parse(arguments: Value, limits: FetchUrlLimits) -> Result<Self, ToolRuntimeError> {
        let arguments: Arguments = serde_json::from_value(arguments)
            .map_err(|_| invalid("fetch_url arguments are invalid"))?;
        let text = require_text(&arguments.url, MAX_URL_BYTES, "url")?;
        let mut url =
            Url::parse(&text).map_err(|_| invalid("url must be an absolute https URL"))?;
        if url.scheme() == "http" {
            url.set_scheme("https")
                .map_err(|()| invalid("url must be an absolute https URL"))?;
        }
        let url = checked(url).map_err(|refusal| invalid(refusal.message()))?;
        let cap = limits.max_bytes() as usize;
        let max_bytes = match arguments.max_bytes {
            None => cap,
            Some(0) => return Err(invalid("max_bytes must be at least 1")),
            Some(requested) => {
                usize::try_from(requested).map_or(cap, |requested| requested.min(cap))
            }
        };
        Ok(Self { url, max_bytes })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UrlRefusal {
    Scheme,
    Credentials,
    Host,
}

impl UrlRefusal {
    const fn message(self) -> &'static str {
        match self {
            Self::Scheme => "url must be an absolute https URL",
            Self::Credentials => "url must not carry a user name or password",
            Self::Host => "url must name a host",
        }
    }
}

/// An `https` URL with a host and no credentials, without its fragment.
fn checked(mut url: Url) -> Result<Url, UrlRefusal> {
    if url.scheme() != "https" {
        return Err(UrlRefusal::Scheme);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UrlRefusal::Credentials);
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(UrlRefusal::Host);
    }
    url.set_fragment(None);
    Ok(url)
}

fn host(url: &Url) -> &str {
    url.host_str().unwrap_or_default()
}

/// The shared state of every call in one session.
struct Fetcher {
    network: Network,
    limits: FetchUrlLimits,
    user_agent: HeaderValue,
}

/// Where one session's hops go.
enum Network {
    /// A public-only HTTPS client, checked on every connect address.
    #[cfg(not(target_arch = "wasm32"))]
    Client(Client),
    /// A host's Fetch port whose outbound admits public addresses only.
    #[cfg(any(test, target_arch = "wasm32"))]
    Port(Arc<dyn HttpTransport + Send + Sync>),
}

/// One hop's response head and its unread body.
struct Hop {
    status: StatusCode,
    location: Option<String>,
    content_type: Option<String>,
    body: HopBody,
}

enum HopBody {
    #[cfg(not(target_arch = "wasm32"))]
    Client(Box<ResponseBody>),
    #[cfg(any(test, target_arch = "wasm32"))]
    Port(HttpBody),
}

/// A response the call settled on: the last hop, with at most its cap of
/// body bytes.
#[derive(Debug)]
pub(crate) struct Fetched {
    pub(crate) requested: Url,
    pub(crate) final_url: Url,
    pub(crate) status: StatusCode,
    pub(crate) content_type: Option<String>,
    pub(crate) body: Vec<u8>,
    /// The body continued past the cap.
    pub(crate) truncated: bool,
    pub(crate) max_bytes: usize,
}

/// Why a call produced no response to render; every variant is a tool
/// error the model reads.
#[derive(Debug)]
pub(crate) enum FetchError {
    /// The address policy refused the destination.
    Refused {
        host: String,
        local_name: bool,
    },
    /// A redirect pointed from https to http.
    Downgrade {
        location: String,
    },
    /// A redirect pointed at no usable https URL.
    BadRedirect {
        refusal: String,
    },
    TooManyRedirects,
    Timeout {
        seconds: u16,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Transport {
        host: String,
        failure: Failure,
    },
    /// The host's Fetch port failed the hop.
    #[cfg(any(test, target_arch = "wasm32"))]
    Port {
        host: String,
        failure: HttpTransportError,
    },
    /// The URL could not be expressed as one request.
    #[cfg(not(target_arch = "wasm32"))]
    Unrequestable,
}

impl FetchError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Refused {
                host,
                local_name: true,
            } => format!(
                "fetch_url refused {host}: the name is reserved for the local machine or a \
                 cloud metadata service"
            ),
            Self::Refused {
                host,
                local_name: false,
            } => format!(
                "fetch_url refused {host}: it resolves to no public internet address \
                 (loopback, private, link-local, shared, metadata, documentation and reserved \
                 ranges are refused)"
            ),
            Self::Downgrade { location } => {
                format!("fetch_url refused a redirect from https to http: {location}")
            }
            Self::BadRedirect { refusal } => format!("fetch_url refused a redirect: {refusal}"),
            Self::TooManyRedirects => {
                format!("fetch_url stopped after {MAX_FETCH_REDIRECTS} redirects")
            }
            Self::Timeout { seconds } => format!("fetch_url timed out after {seconds} s"),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Transport { host, failure } => match failure.kind() {
                ErrorKind::Resolution => format!("fetch_url could not resolve {host}"),
                ErrorKind::Tls => format!("fetch_url could not establish TLS with {host}"),
                _ => format!("fetch_url could not fetch from {host}: {failure}"),
            },
            #[cfg(any(test, target_arch = "wasm32"))]
            Self::Port { host, failure } => {
                format!("fetch_url could not fetch from {host}: {failure}")
            }
            #[cfg(not(target_arch = "wasm32"))]
            Self::Unrequestable => String::from("fetch_url cannot request this URL"),
        }
    }
}

impl Fetcher {
    /// Follows at most [`MAX_FETCH_REDIRECTS`] redirects, each re-checked,
    /// and reads the final body up to its cap.
    async fn fetch(&self, call: &Call, deadline: Instant) -> Result<Fetched, FetchError> {
        let mut current = call.url.clone();
        let mut redirects = 0;
        loop {
            let hop = match &self.network {
                #[cfg(not(target_arch = "wasm32"))]
                Network::Client(client) => self.exchange(client, &current, deadline).await?,
                #[cfg(any(test, target_arch = "wasm32"))]
                Network::Port(port) => self.port_exchange(port, &current, deadline).await?,
            };
            if hop.status.is_redirection()
                && let Some(location) = hop.location
            {
                if redirects == MAX_FETCH_REDIRECTS {
                    return Err(FetchError::TooManyRedirects);
                }
                redirects += 1;
                current = redirect_target(&current, &location)?;
                continue;
            }
            let cap = if hop.status.as_u16() >= 400 {
                content::ERROR_BODY_BYTES
            } else {
                call.max_bytes
            };
            let (body, truncated) = self.read_body(hop.body, cap, &current, deadline).await?;
            return Ok(Fetched {
                requested: call.url.clone(),
                final_url: current,
                status: hop.status,
                content_type: hop.content_type,
                body,
                truncated,
                max_bytes: call.max_bytes,
            });
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn exchange(
        &self,
        client: &Client,
        url: &Url,
        deadline: Instant,
    ) -> Result<Hop, FetchError> {
        let host_text = host(url);
        let origin = match url.port() {
            Some(port) => format!("https://{host_text}:{port}/"),
            None => format!("https://{host_text}/"),
        };
        let origin = Origin::parse(&origin).map_err(|_| FetchError::Unrequestable)?;
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("accept"),
            HeaderValue::from_static(ACCEPT),
        );
        headers.insert(
            HeaderName::from_static("accept-encoding"),
            HeaderValue::from_static("identity"),
        );
        headers.insert(
            HeaderName::from_static("user-agent"),
            self.user_agent.clone(),
        );
        let request = Request::new(
            origin,
            Method::GET,
            &url[url::Position::BeforePath..url::Position::AfterQuery],
            headers,
            Bytes::new(),
            client.limits(),
        )
        .map_err(|_| FetchError::Unrequestable)?;
        let response = client
            .execute(request, ExchangeControl::new(deadline))
            .await
            .map_err(|failure| self.failure(url, failure))?;
        Ok(Hop {
            status: response.status(),
            location: header_text(&response, "location"),
            content_type: header_text(&response, "content-type"),
            body: HopBody::Client(Box::new(response.into_body())),
        })
    }

    /// One hop over the host's Fetch port. The port cannot report the
    /// address it connects, so the reserved names and every non-public
    /// literal address are refused here; the port's own outbound refuses
    /// a name that resolves to no public address.
    #[cfg(any(test, target_arch = "wasm32"))]
    async fn port_exchange(
        &self,
        port: &Arc<dyn HttpTransport + Send + Sync>,
        url: &Url,
        deadline: Instant,
    ) -> Result<Hop, FetchError> {
        let host_text = host(url);
        let policy = AddressPolicy::public_only();
        let local_name = policy.refuses_host_name(host_text);
        let literal = match url.host() {
            Some(url::Host::Ipv4(address)) => Some(std::net::IpAddr::V4(address)),
            Some(url::Host::Ipv6(address)) => Some(std::net::IpAddr::V6(address)),
            _ => None,
        };
        if local_name || literal.is_some_and(|address| !policy.admits(address)) {
            return Err(FetchError::Refused {
                host: host_text.to_owned(),
                local_name,
            });
        }
        let request = HttpRequest::new("GET", url.as_str())
            .header("accept", ACCEPT)
            .header("accept-encoding", "identity")
            .header("user-agent", self.user_agent.as_bytes());
        let port_failure = |failure| FetchError::Port {
            host: host_text.to_owned(),
            failure,
        };
        let response = before(deadline, port.send(request))
            .await
            .ok_or_else(|| self.timeout())?
            .map_err(port_failure)?;
        let status = StatusCode::from_u16(response.status()).map_err(|_| {
            port_failure(HttpTransportError::new(
                plakous_model::HttpTransportErrorKind::Exchange,
                "the response status is invalid",
            ))
        })?;
        let field = |name: &str| {
            response
                .headers()
                .iter()
                .find(|(field, _)| field.eq_ignore_ascii_case(name))
                .and_then(|(_, value)| std::str::from_utf8(value).ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        Ok(Hop {
            status,
            location: field("location"),
            content_type: field("content-type"),
            body: HopBody::Port(response.into_body()),
        })
    }

    async fn read_body(
        &self,
        body: HopBody,
        cap: usize,
        url: &Url,
        deadline: Instant,
    ) -> Result<(Vec<u8>, bool), FetchError> {
        #[cfg(not(any(test, target_arch = "wasm32")))]
        let _ = deadline;
        let mut bytes = Vec::new();
        match body {
            #[cfg(not(target_arch = "wasm32"))]
            HopBody::Client(mut body) => {
                while let Some(chunk) = body.next_chunk().await {
                    let chunk = chunk.map_err(|failure| self.failure(url, failure))?;
                    if fill(&mut bytes, &chunk, cap) {
                        return Ok((bytes, true));
                    }
                }
            }
            #[cfg(any(test, target_arch = "wasm32"))]
            HopBody::Port(mut body) => {
                use futures_util::StreamExt as _;
                while let Some(chunk) = before(deadline, body.next())
                    .await
                    .ok_or_else(|| self.timeout())?
                {
                    let chunk = chunk.map_err(|failure| FetchError::Port {
                        host: host(url).to_owned(),
                        failure,
                    })?;
                    if fill(&mut bytes, &chunk, cap) {
                        return Ok((bytes, true));
                    }
                }
            }
        }
        Ok((bytes, false))
    }

    #[cfg(any(test, target_arch = "wasm32"))]
    const fn timeout(&self) -> FetchError {
        FetchError::Timeout {
            seconds: self.limits.timeout_seconds(),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn failure(&self, url: &Url, failure: Failure) -> FetchError {
        let host = host(url).to_owned();
        match failure.kind() {
            ErrorKind::AddressRefused => FetchError::Refused {
                local_name: AddressPolicy::public_only().refuses_host_name(&host),
                host,
            },
            ErrorKind::DeadlineExceeded => FetchError::Timeout {
                seconds: self.limits.timeout_seconds(),
            },
            _ => FetchError::Transport { host, failure },
        }
    }
}

/// Appends `chunk` to `bytes` up to `cap`; `true` when the chunk ran past it.
fn fill(bytes: &mut Vec<u8>, chunk: &[u8], cap: usize) -> bool {
    let room = cap - bytes.len();
    if chunk.len() > room {
        bytes.extend_from_slice(&chunk[..room]);
        return true;
    }
    bytes.extend_from_slice(chunk);
    false
}

/// `future`'s output, or `None` once `deadline` passes first.
#[cfg(any(test, target_arch = "wasm32"))]
async fn before<F: Future>(deadline: Instant, future: F) -> Option<F::Output> {
    #[cfg(not(target_arch = "wasm32"))]
    let output = tokio::time::timeout_at(deadline.into(), future).await;
    #[cfg(target_arch = "wasm32")]
    let output = plakous_model::local_runtime::timeout(
        deadline.saturating_duration_since(Instant::now()),
        future,
    )
    .await;
    output.ok()
}

#[cfg(not(target_arch = "wasm32"))]
fn header_text(response: &Response, name: &'static str) -> Option<String> {
    response
        .headers()
        .get(&HeaderName::from_static(name))
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// The next hop of a redirect from `current`: re-parsed and re-checked like
/// the first URL, except that http is a downgrade, never an upgrade.
fn redirect_target(current: &Url, location: &str) -> Result<Url, FetchError> {
    let next = current
        .join(location)
        .map_err(|_| FetchError::BadRedirect {
            refusal: String::from("the location is not a URL"),
        })?;
    if next.scheme() == "http" {
        let mut shown = next;
        shown.set_fragment(None);
        return Err(FetchError::Downgrade {
            location: shown.to_string(),
        });
    }
    checked(next).map_err(|refusal| FetchError::BadRedirect {
        refusal: refusal.message().replacen("url", "the location", 1),
    })
}

struct FetchUrlTool {
    fetcher: Arc<Fetcher>,
    image_results: bool,
}

impl ToolExecutor for FetchUrlTool {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            context.check_cancelled()?;
            let call = Call::parse(
                invocation.arguments().value().as_ref().clone(),
                self.fetcher.limits,
            )?;
            let subject = match call.url.port() {
                Some(port) => format!("{}:{port}", host(&call.url)),
                None => host(&call.url).to_owned(),
            };
            let _ = context.progress().report(&subject, None, None);
            let deadline = Instant::now()
                + Duration::from_secs(u64::from(self.fetcher.limits.timeout_seconds()));
            let fetched = tokio::select! {
                biased;
                () = context.cancellation().cancelled() => return Err(cancelled()),
                fetched = run(&self.fetcher, &call, deadline) => fetched?,
            };
            let fetched = match fetched {
                Ok(fetched) => fetched,
                Err(error) => {
                    return Ok(ToolOutcome::failure_text(error.message())?
                        .with_presentation_subject(subject));
                }
            };
            let sessions = context.environment().existing_joined_process_sessions();
            let accepts_images = self.image_results
                && plakous_tools::internal::visual_read(context.environment())
                    .is_some_and(plakous_tools::internal::VisualReadSession::accepts_images);
            #[cfg(not(target_arch = "wasm32"))]
            let rendered = tokio::select! {
                biased;
                () = context.cancellation().cancelled() => return Err(cancelled()),
                rendered = render_off_thread(fetched, sessions, deadline, self.fetcher.limits, accepts_images) => rendered,
            }?;
            // A Worker isolate has no threads: conversion runs on the call's
            // own stack, bounded by the depth check before the walk.
            #[cfg(target_arch = "wasm32")]
            let rendered = content::render(&fetched, &mut spiller(sessions), accepts_images)?;
            Ok(rendered.with_presentation_subject(subject))
        })
    }
}

/// One call's fetch. On wasm32 the host's Fetch futures are `!Send`, so
/// the fetch runs detached on the local runtime and only its owned result
/// crosses back; dropping the call aborts it.
async fn run(
    fetcher: &Arc<Fetcher>,
    call: &Call,
    deadline: Instant,
) -> Result<Result<Fetched, FetchError>, ToolRuntimeError> {
    #[cfg(not(target_arch = "wasm32"))]
    return Ok(fetcher.fetch(call, deadline).await);
    #[cfg(target_arch = "wasm32")]
    {
        let (fetcher, call) = (Arc::clone(fetcher), call.clone());
        crate::runtime::detached(async move { fetcher.fetch(&call, deadline).await })
            .await
            .ok_or_else(|| {
                ToolRuntimeError::new(ToolRuntimeErrorKind::Execution, "fetch_url did not finish")
            })
    }
}

fn cancelled() -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::Cancelled, "fetch_url was cancelled")
}

/// Spills oversized text into an issued job-output file, when the session
/// has a jobs root.
fn spiller(
    sessions: Option<plakous_tools::JoinedProcessSessions>,
) -> impl FnMut(&[u8]) -> Option<String> {
    move |bytes: &[u8]| {
        sessions
            .as_ref()
            .and_then(|sessions| sessions.spill_output(bytes))
            .map(|file| file.path)
    }
}

/// Converts and renders on a dedicated thread, bounded by the call's
/// deadline. Spilling walks the jobs root, so it runs there too.
#[cfg(not(target_arch = "wasm32"))]
async fn render_off_thread(
    fetched: Fetched,
    sessions: Option<plakous_tools::JoinedProcessSessions>,
    deadline: Instant,
    limits: FetchUrlLimits,
    accepts_images: bool,
) -> Result<ToolOutcome, ToolRuntimeError> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name(String::from("fetch_url-render"))
        .stack_size(RENDER_STACK_BYTES)
        .spawn(move || {
            let _ = sender.send(content::render(
                &fetched,
                &mut spiller(sessions),
                accepts_images,
            ));
        })
        .map_err(|error| {
            ToolRuntimeError::from_sensitive_source(
                ToolRuntimeErrorKind::Execution,
                "fetch_url could not start rendering",
                &error,
            )
        })?;
    match tokio::time::timeout_at(deadline.into(), receiver).await {
        Ok(Ok(rendered)) => rendered,
        Ok(Err(_)) => Err(ToolRuntimeError::new(
            ToolRuntimeErrorKind::Execution,
            "fetch_url rendering did not finish",
        )),
        Err(_) => ToolOutcome::failure_text(
            FetchError::Timeout {
                seconds: limits.timeout_seconds(),
            }
            .message(),
        ),
    }
}

#[cfg(test)]
mod tests;
