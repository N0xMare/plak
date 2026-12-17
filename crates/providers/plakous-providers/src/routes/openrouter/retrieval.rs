//! Hosted web search on the `OpenRouter` route: one isolated Chat side
//! request per call with the gateway `web` plugin, on the session's own key,
//! discovered model and client, whatever wire the session itself speaks.
//! Every physical request is admitted at the key's current generation and
//! refused once the discovery evidence expires; it never falls back to
//! another route or account.

use std::fmt;
use std::sync::Arc;

use plakous_model::{CancellationToken, Clock, Timestamp};
use serde_json::{Value, json};

use super::{
    CHAT, OpenRouterBuildError, OpenRouterChatModelEvidence, OpenRouterCredentialPurpose,
    OpenRouterRoute, ReasoningFacts, attribution, extensions,
};
use crate::codec::side::{Hosted, Query, RetrievalRequest, SideRoute};
use crate::dispatch::DispatchGuard;
use crate::exchange::family::Client;
use crate::exchange::side_request::{
    RetrievalError, RetrievalErrorKind, RetrievalLimits, RetrievalOutcome, RetrievalSource,
    RetrievalUsage,
};
use crate::registry::{Api, HeaderList};
use crate::transport::{Origin, RouteTransport};

/// The effort ladder, lowest first, in `OpenRouter`'s spelling.
const EFFORT_LADDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// One session's hosted web search.
pub struct OpenRouterRetrieval {
    side: SideRoute,
    model: String,
    reasoning: Option<Value>,
    provider: Value,
    expires_at: Timestamp,
    clock: Arc<dyn Clock>,
}

impl OpenRouterRetrieval {
    /// Binds side requests to `route`'s key and the session's discovered
    /// model; `transport` decides whether `client` reaches upstream directly
    /// or through the credential gateway.
    ///
    /// # Errors
    /// Refuses evidence that is stale or belongs to another route.
    pub fn new(
        route: &OpenRouterRoute,
        evidence: &OpenRouterChatModelEvidence,
        client: Client,
        transport: &RouteTransport,
    ) -> Result<Self, OpenRouterBuildError> {
        if !evidence.validates(route.identity(), route.clock.now()) {
            return Err(OpenRouterBuildError::StaleEvidence);
        }
        let custodian = route.custodian(OpenRouterCredentialPurpose::Retrieval);
        let guard = DispatchGuard::new(custodian, OpenRouterRoute::slot()?, None);
        let origin = Origin::parse(CHAT.origin).map_err(|_| OpenRouterBuildError::Configuration)?;
        let mut headers = HeaderList::new();
        let mut push = || {
            if route.identity().attributed() {
                attribution(&CHAT, &mut headers)?;
            }
            headers.push(&CHAT, "x-openrouter-metadata", "enabled")
        };
        push().map_err(|_| OpenRouterBuildError::Configuration)?;
        let side = SideRoute::new(&CHAT, origin, client, transport, guard).with_headers(headers);
        let mut provider = extensions(route.identity(), Api::Chat);
        Ok(Self {
            side,
            model: evidence.model().as_str().to_owned(),
            reasoning: lowest_reasoning(evidence.reasoning()),
            provider: provider.remove("provider").unwrap_or_default(),
            expires_at: evidence.expires_at(),
            clock: Arc::clone(&route.clock),
        })
    }

    /// Replaces the exchange bound and backoff sample.
    #[must_use]
    pub fn with_limits(mut self, limits: RetrievalLimits) -> Self {
        self.side = self
            .side
            .with_limits(limits.exchange_timeout, limits.jitter);
        self
    }

    /// The exact side request for `query` restricted to `include_domains`
    /// and away from `exclude_domains`.
    #[must_use]
    pub fn request(
        &self,
        query: &str,
        include_domains: Vec<String>,
        exclude_domains: Vec<String>,
    ) -> RetrievalRequest {
        RetrievalRequest {
            model: self.model.clone(),
            hosted: Hosted::OpenRouter {
                reasoning: self.reasoning.clone(),
                provider: self.provider.clone(),
            },
            query: Query::WebSearch {
                query: query.to_owned(),
                allowed_domains: include_domains,
                blocked_domains: exclude_domains,
                max_uses: 1,
            },
        }
    }

    /// Runs one side request under the bounded turn retry.
    ///
    /// # Errors
    /// The side request's final failure; expired evidence refuses unsent.
    pub async fn retrieve(
        &self,
        request: &RetrievalRequest,
        cancellation: &CancellationToken,
    ) -> Result<RetrievalOutcome, RetrievalError> {
        if self.clock.now() >= self.expires_at {
            return Err(RetrievalError::new(
                RetrievalErrorKind::Unauthorized,
                "side request authority is not current: the model's discovery evidence expired",
            ));
        }
        let retrieved = self.side.retrieve(request, cancellation).await;
        let retrieved = retrieved.map_err(|error| {
            use crate::codec::side::SideErrorKind as S;
            let kind = match error.kind {
                S::InvalidRequest => RetrievalErrorKind::InvalidRequest,
                S::Unauthorized => RetrievalErrorKind::Unauthorized,
                S::Rejected => RetrievalErrorKind::Rejected,
                S::Unavailable => RetrievalErrorKind::Unavailable,
                S::InvalidResponse => RetrievalErrorKind::InvalidResponse,
                S::Cancelled => RetrievalErrorKind::Cancelled,
            };
            let mapped = RetrievalError::new(kind, error.message.as_str());
            let mapped = mapped.with_physical_requests(error.physical);
            match error.status {
                Some(status) => mapped.with_status(status),
                None => mapped,
            }
        })?;
        Ok(RetrievalOutcome {
            text: retrieved.text,
            sources: (retrieved.sources.into_iter())
                .map(|source| RetrievalSource {
                    url: source.url,
                    title: source.title,
                })
                .collect(),
            usage: RetrievalUsage {
                input_tokens: retrieved.usage.input_tokens,
                output_tokens: retrieved.usage.output_tokens,
                hosted_requests: retrieved.usage.hosted_requests,
            },
            exchanges: retrieved.exchanges,
        })
    }
}

/// The lowest reasoning the model admits: off where reasoning is optional
/// but on by default, the lowest attested effort where it is mandatory.
fn lowest_reasoning(facts: Option<&ReasoningFacts>) -> Option<Value> {
    let facts = facts?;
    if facts.mandatory() {
        let efforts = facts.supported_efforts()?;
        let lowest = EFFORT_LADDER
            .into_iter()
            .find(|rung| efforts.iter().any(|effort| effort == rung))?;
        return Some(json!({"effort": lowest, "exclude": true}));
    }
    facts.default_enabled().then(|| json!({"enabled": false}))
}

impl fmt::Debug for OpenRouterRetrieval {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenRouterRetrieval")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}
