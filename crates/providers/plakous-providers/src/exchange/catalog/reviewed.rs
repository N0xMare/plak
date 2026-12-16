//! Common bounds and session facts for the reviewed API-key model catalogs.

use plakous_model::ReasoningEffort;

pub(crate) const MAX_MODELS: usize = 2048;
pub(crate) const MAX_ID_BYTES: usize = 128;

// The xAI census has a different envelope and permits additive metadata.
#[cfg(any(feature = "anthropic", feature = "openai"))]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewedTable<Row> {
    #[allow(dead_code, reason = "review metadata checked by the catalog tests")]
    pub(crate) revision: String,
    #[serde(rename = "reviewed_at")]
    _reviewed_at: String,
    #[serde(rename = "sources")]
    _sources: Vec<String>,
    pub(crate) models: Vec<Row>,
}

#[cfg(any(feature = "openai", feature = "xai"))]
pub(crate) fn accept_tokens<Row: Clone>(
    rows: &[Row],
    id: impl Fn(&Row) -> &str,
) -> Result<Vec<Row>, &'static str> {
    crate::exchange::catalog::accept_listed(
        rows,
        MAX_MODELS,
        id,
        |id| Ok(crate::exchange::catalog::safe_id(id, MAX_ID_BYTES, b"-._:")),
        |_| Ok(()),
    )
}

#[cfg(any(feature = "openai", feature = "xai"))]
pub(crate) fn has_marker(id: &str, markers: &[&str]) -> bool {
    let id = id.to_ascii_lowercase();
    markers.iter().any(|marker| id.contains(marker))
}

// Keep each provider's nominal model and status types at the public boundary.
macro_rules! model_accessors {
    ($status:ty) => {
        /// Exact model id.
        #[must_use]
        pub fn id(&self) -> &str {
            &self.id
        }
        /// Admission status under the reviewed profile rules.
        #[must_use]
        pub const fn status(&self) -> &$status {
            &self.status
        }
        /// Published effort levels in reviewed ladder order.
        #[must_use]
        pub fn efforts(&self) -> &[plakous_model::ReasoningEffort] {
            &self.efforts
        }
        /// Output token bound for this model.
        #[must_use]
        pub const fn max_tokens(&self) -> u32 {
            self.max_tokens
        }
        /// Working-window cap, when one is reviewed.
        #[must_use]
        pub const fn price_threshold_input_tokens(&self) -> Option<u64> {
            self.price_threshold_input_tokens
        }
    };
}
pub(crate) use model_accessors;

// The chosen input window is bound separately. The v2 xAI encoding omits
// the profile frame entirely; the other two encode even an empty profile.
pub(crate) fn facts_digest(
    domain: &[u8],
    id: &str,
    profile: Option<&str>,
    efforts: &[ReasoningEffort],
    max_tokens: u32,
) -> String {
    let efforts = efforts
        .iter()
        .map(|effort| match effort {
            ReasoningEffort::None => "none",
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::XHigh => "xhigh",
            ReasoningEffort::Max => "max",
            _ => "other",
        })
        .collect::<Vec<_>>()
        .join(",");
    let limit = max_tokens.to_be_bytes();
    let mut parts = vec![domain, id.as_bytes()];
    if let Some(profile) = profile {
        parts.push(profile.as_bytes());
    }
    parts.extend([efforts.as_bytes(), &limit]);
    plakous_model::sha256_hex(&parts)
}

#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    any(feature = "xai", all(feature = "openai", not(target_arch = "wasm32")))
))]
pub(crate) async fn bearer_listing<Row, E>(
    client: &crate::exchange::family::Client,
    origin: crate::transport::Origin,
    path: &str,
    authorization: crate::transport::HeaderValue,
    error: fn(&str) -> E,
    parse: fn(&[u8]) -> Result<Vec<Row>, E>,
) -> Result<Vec<Row>, E> {
    use crate::exchange::catalog::listing;
    let deadline = listing::deadline().map_err(error)?;
    let body = listing::authorized_page(client, origin, path, authorization, deadline)
        .await
        .map_err(|cause| error(&cause.to_string()))?;
    parse(&body)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[allow(
    clippy::expect_used,
    reason = "loopback responses must fail the listing"
)]
pub(crate) mod tests;
