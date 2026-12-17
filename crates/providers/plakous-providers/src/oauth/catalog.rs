//! Account-scoped, finite catalog evidence. Re-reading a row can extend its
//! window, never select a different model, account or login epoch.
use crate::auth::{
    CompatibilityDrift,
    custody::{AccountFacts, CustodySlot, CustodyStatus, ExpectedFence, IdentityDigest},
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const CODEX_VERSION: &str = "0.177.3";
pub(crate) const TTL: u64 = 6 * 60 * 60;
pub(crate) const LIMIT: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CatalogError {
    #[error("invalid authenticated catalog")]
    Invalid,
    #[error("the selected catalog row is not available")]
    Missing,
    #[error("the catalog contract changed")]
    Drift(CompatibilityDrift),
    #[error("the admitted catalog binding changed")]
    Changed,
    #[error("the catalog exchange failed")]
    Unavailable,
}
#[derive(Clone, Copy, Debug, Default, Deserialize, serde::Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ToolMode {
    #[default]
    Direct,
    CodeMode,
    CodeModeOnly,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window {
    pub context: u32,
    pub projected: u64,
    pub auto_compact: Option<u64>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub model: String,
    pub window: Window,
    pub tool_mode: ToolMode,
    pub lite: bool,
    pub image: bool,
    pub reasoning: Vec<String>,
    pub default_reasoning: Option<String>,
    pub service_tiers: Vec<String>,
    pub default_service_tier: Option<String>,
    pub guidance: Option<String>,
    pub listed: bool,
    pub priority: i32,
}
#[derive(Clone, Eq, PartialEq)]
struct Binding {
    slot: CustodySlot,
    fence: ExpectedFence,
    authority: IdentityDigest,
    selection: IdentityDigest,
}
impl Binding {
    fn new(facts: &AccountFacts) -> Result<Self, CatalogError> {
        if facts.status != CustodyStatus::Ready {
            return Err(CatalogError::Changed);
        }
        Ok(Self {
            slot: facts.slot.clone(),
            fence: facts.expected_fence().ok_or(CatalogError::Changed)?,
            authority: facts.credential_authority.ok_or(CatalogError::Changed)?,
            selection: facts.selection_epoch_digest.ok_or(CatalogError::Changed)?,
        })
    }
    fn continues(&self, old: &Self) -> bool {
        self.slot == old.slot
            && self.fence.account_binding == old.fence.account_binding
            && self.authority == old.authority
            && self.selection == old.selection
            && self.fence.generation >= old.fence.generation
    }
}
pub struct Catalog {
    binding: Binding,
    observed: u64,
    entries: BTreeMap<String, Row>,
    drift: BTreeMap<String, CompatibilityDrift>,
}
pub struct Receipt {
    binding: Binding,
    observed: u64,
    row: Row,
}
impl Receipt {
    #[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
    pub(crate) fn continues(&self, facts: &AccountFacts, now: u64) -> bool {
        now >= self.observed
            && now < self.expires_at()
            && Binding::new(facts).is_ok_and(|binding| binding.continues(&self.binding))
    }
    #[must_use]
    pub const fn row(&self) -> &Row {
        &self.row
    }
    #[must_use]
    pub const fn expires_at(&self) -> u64 {
        self.observed.saturating_add(TTL)
    }
    #[must_use]
    pub fn current(&self, facts: &AccountFacts, now: u64) -> bool {
        now >= self.observed
            && now < self.expires_at()
            && Binding::new(facts).is_ok_and(|binding| binding == self.binding)
    }
    pub fn renew(&self, catalog: &Catalog, at: u64) -> Result<Self, CatalogError> {
        let next = catalog.admit(&self.row.model, at)?;
        if !next.binding.continues(&self.binding)
            || next.observed < self.observed
            || next.row != self.row
        {
            return Err(CatalogError::Changed);
        }
        Ok(next)
    }
}
impl Catalog {
    pub fn listed(&self) -> Vec<&Row> {
        let mut rows: Vec<_> = self.entries.values().filter(|row| row.listed).collect();
        rows.sort_by_key(|row| row.priority);
        rows
    }
    pub fn admit(&self, model: &str, at: u64) -> Result<Receipt, CatalogError> {
        if at < self.observed || at >= self.observed.saturating_add(TTL) {
            return Err(CatalogError::Unavailable);
        }
        if let Some(reason) = self.drift.get(model) {
            return Err(CatalogError::Drift(reason.clone()));
        }
        Ok(Receipt {
            row: self
                .entries
                .get(model)
                .ok_or(CatalogError::Missing)?
                .clone(),
            binding: self.binding.clone(),
            observed: self.observed,
        })
    }
    pub fn decode(body: &[u8], facts: &AccountFacts, observed: u64) -> Result<Self, CatalogError> {
        if body.len() > LIMIT {
            return Err(CatalogError::Invalid);
        }
        let document: Value = serde_json::from_slice(body).map_err(|_| CatalogError::Invalid)?;
        let (key, max) = match facts.slot.kind() {
            "codex" => ("models", 256),
            "grok" => ("data", 256),
            _ => return Err(CatalogError::Invalid),
        };
        let rows = document[key]
            .as_array()
            .filter(|rows| !rows.is_empty() && rows.len() <= max)
            .ok_or(CatalogError::Invalid)?;
        let mut catalog = Self {
            binding: Binding::new(facts)?,
            observed,
            entries: BTreeMap::new(),
            drift: BTreeMap::new(),
        };
        let mut seen = BTreeSet::new();
        let mut effective = BTreeSet::new();
        for row in rows {
            if key == "data" {
                if let Some(entry) = grok(row, &mut seen, &mut effective)? {
                    catalog.entries.insert(entry.model.clone(), entry);
                }
                continue;
            }
            let Some(slug) = row["slug"].as_str().filter(|slug| valid_id(slug)) else {
                continue;
            };
            if !seen.insert(slug) {
                catalog.entries.remove(slug);
                catalog.drift.remove(slug);
                continue;
            }
            if row["visibility"] == "none" {
                continue;
            }
            match codex(row, slug) {
                Ok(entry) => {
                    catalog.entries.insert(slug.into(), entry);
                }
                Err(CatalogError::Drift(reason)) => {
                    catalog.drift.insert(slug.into(), reason);
                }
                Err(_) => (),
            }
        }
        if catalog.entries.is_empty() {
            return Err(catalog
                .drift
                .into_values()
                .next()
                .map_or(CatalogError::Missing, CatalogError::Drift));
        }
        Ok(catalog)
    }
}
fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'))
}
fn version(s: &str) -> Option<[u64; 3]> {
    if s.len() > 64 || !s.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let mut parts = s.split('.');
    let value = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(value)
}
fn positive(value: &Value) -> Result<u32, CatalogError> {
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or(CatalogError::Invalid)
}
fn codex(row: &Value, slug: &str) -> Result<Row, CatalogError> {
    use CatalogError::Invalid;
    let drift = |field, pinned| {
        CatalogError::Drift(CompatibilityDrift::CatalogField {
            model: slug.into(),
            field,
            served: "unsupported".into(),
            pinned,
        })
    };
    if !row["minimal_client_version"].is_null() {
        let required = row["minimal_client_version"].as_str().unwrap_or_default();
        let floor =
            version(required).ok_or_else(|| drift("minimal_client_version", "semantic version"))?;
        if Some(floor) > version(CODEX_VERSION) {
            return Err(CatalogError::Drift(CompatibilityDrift::ClientVersion {
                required: required.into(),
                pinned: CODEX_VERSION,
            }));
        }
    }
    let listed = match row["visibility"].as_str() {
        Some("list") => true,
        Some("hide") => false,
        _ => return Err(drift("visibility", "list, hide or none")),
    };
    let tool_mode = if row["tool_mode"].is_null() {
        ToolMode::Direct
    } else {
        ToolMode::deserialize(&row["tool_mode"])
            .map_err(|_| drift("tool_mode", "direct, code_mode or code_mode_only"))?
    };
    if !matches!(
        row["shell_type"].as_str(),
        Some("default" | "local" | "unified_exec" | "shell_command")
    ) {
        return Err(drift("shell_type", "local tools"));
    }
    let image = if let Some(items) = row.get("input_modalities") {
        let modes = items
            .as_array()
            .ok_or_else(|| drift("input_modalities", "text input"))?;
        let unique = modes
            .iter()
            .map(Value::as_str)
            .collect::<Option<BTreeSet<_>>>()
            .ok_or(Invalid)?;
        if !unique.contains("text") {
            return Err(drift("input_modalities", "text input"));
        }
        if unique.len() != modes.len() {
            return Err(Invalid);
        }
        unique.contains("image")
    } else {
        true
    };
    let mut efforts = BTreeSet::new();
    let mut reasoning = Vec::new();
    for level in row["supported_reasoning_levels"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let effort = level["effort"].as_str().ok_or(Invalid)?;
        if !efforts.insert(effort) {
            return Err(Invalid);
        }
        // Codex-only ultra is neither offered nor accepted.
        if matches!(effort, "low" | "medium" | "high" | "xhigh" | "max") {
            reasoning.push(effort.to_owned());
        }
    }
    if reasoning.is_empty() {
        return Err(drift("supported_reasoning_levels", "named reasoning"));
    }
    let default_reasoning = row["default_reasoning_level"]
        .as_str()
        .filter(|s| *s != "ultra")
        .map(str::to_owned);
    if default_reasoning
        .as_ref()
        .is_some_and(|s| !reasoning.contains(s))
    {
        return Err(Invalid);
    }
    let mut service_tiers = Vec::new();
    let mut default_service_tier = row["default_service_tier"].as_str().map(str::to_owned);
    let mut found = default_service_tier.is_none();
    for tier in row["service_tiers"].as_array().into_iter().flatten() {
        let id = tier["id"].as_str().ok_or(Invalid)?.to_owned();
        found |= default_service_tier.as_ref() == Some(&id);
        if matches!(id.as_str(), "priority" | "ultrafast") {
            if service_tiers.contains(&id) {
                return Err(Invalid);
            }
            service_tiers.push(id);
        }
    }
    if !found {
        return Err(Invalid);
    }
    default_service_tier = default_service_tier.filter(|s| service_tiers.contains(s));
    let optional = |key: &str| {
        row.get(key)
            .filter(|v| !v.is_null())
            .map(positive)
            .transpose()
    };
    let max = optional("max_context_window")?;
    let context = optional("context_window")?.or(max).ok_or(Invalid)?;
    let percent = row
        .get("effective_context_window_percent")
        .map_or(Ok(95), positive)?;
    let projected = u64::from(context) * u64::from(percent) / 100;
    if max.is_some_and(|max| context > max) || percent > 100 || projected == 0 {
        return Err(Invalid);
    }
    let derived = u64::from(context) * 9 / 10;
    let auto_compact =
        Some(optional("auto_compact_token_limit")?.map_or(derived, |n| derived.min(u64::from(n))));
    let guidance = row["model_messages"]["content_filter_guidance"]
        .as_str()
        .filter(|v| !v.trim().is_empty() && v.len() <= 512)
        .map(str::to_owned);
    let priority = i32::try_from(row["priority"].as_i64().ok_or(Invalid)?).map_err(|_| Invalid)?;
    let lite = row
        .get("use_responses_lite")
        .map_or(Some(false), Value::as_bool)
        .ok_or_else(|| drift("use_responses_lite", "boolean"))?;
    Ok(Row {
        model: slug.into(),
        tool_mode,
        lite,
        image,
        listed,
        priority,
        reasoning,
        default_reasoning,
        service_tiers,
        default_service_tier,
        guidance,
        window: Window {
            context,
            projected,
            auto_compact,
        },
    })
}

fn grok<'a>(
    row: &'a Value,
    seen: &mut BTreeSet<&'a str>,
    served: &mut BTreeSet<&'a str>,
) -> Result<Option<Row>, CatalogError> {
    let meta = &row["_meta"];
    let Some(effective) = [
        &row["model"],
        &row["modelId"],
        &row["id"],
        &meta["model"],
        &meta["modelId"],
    ]
    .into_iter()
    .find_map(Value::as_str) else {
        return Ok(None);
    };
    let id = row["id"].as_str().unwrap_or(effective);
    if !valid_id(id) || !valid_id(effective) {
        return Ok(None);
    }
    if !seen.insert(id) || !served.insert(effective) {
        return Err(CatalogError::Invalid);
    }
    if id != effective
        || !matches!(
            id,
            "grok-4.5" | "grok-4.6" | "grok-4.7" | "grok-4.7-build-fast"
        )
    {
        return Ok(None);
    }
    let Some(context) = [
        &row["contextWindow"],
        &row["context_window"],
        &meta["contextWindow"],
        &meta["totalContextTokens"],
    ]
    .into_iter()
    .find(|v| v.is_u64())
    .and_then(|v| positive(v).ok()) else {
        return Ok(None);
    };
    let projected = u64::from(context);
    let auto_compact = matches!(id, "grok-4.5" | "grok-4.6").then_some(projected * 80 / 100);
    let mut reasoning = vec!["low".into(), "medium".into(), "high".into()];
    if id != "grok-4.5" {
        reasoning.push("xhigh".into());
    }
    Ok(Some(Row {
        model: id.into(),
        tool_mode: ToolMode::Direct,
        lite: false,
        image: true,
        listed: true,
        priority: 0,
        reasoning,
        default_reasoning: None,
        service_tiers: Vec::new(),
        default_service_tier: None,
        guidance: None,
        window: Window {
            context,
            projected,
            auto_compact,
        },
    }))
}

#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub async fn fetch(
    client: &crate::transport::Client,
    custodian: &dyn crate::auth::custody::CredentialCustodian,
    slot: &CustodySlot,
    gate: Option<std::sync::Arc<dyn crate::auth::subscription_limit::SubscriptionRequestGate>>,
    budget: crate::dispatch::lookup::LookupBudget,
    renewing: Option<&Receipt>,
) -> Result<Catalog, CatalogError> {
    use super::usage;
    use crate::auth::{custody::RefreshRequest, subscription_limit::CatalogRequestDispatch};
    use crate::dispatch::lookup::{LookupError, get_with_dispatch};
    use CatalogError::{Changed, Unavailable};
    let url = match slot.kind() {
        "codex" => "https://chatgpt.com/backend-api/codex/models?client_version=0.177.3",
        "grok" => "https://cli-chat-proxy.grok.com/v1/models",
        _ => return Err(CatalogError::Invalid),
    };
    let observed = crate::oauth::unix_seconds().ok_or(Unavailable)?;
    let before = Binding::new(&custodian.facts(slot).await.map_err(|_| Unavailable)?)?;
    if before.slot != *slot || renewing.is_some_and(|old| !before.continues(&old.binding)) {
        return Err(Changed);
    }
    let facts = custodian
        .refresh(
            slot,
            RefreshRequest::IfDue {
                expected: before.fence,
            },
        )
        .await
        .map_err(|_| Unavailable)?;
    let current = Binding::new(&facts)?;
    if !current.continues(&before)
        || facts
            .access_expires_at_unix_ms
            .is_none_or(|e| e / 1000 <= observed)
    {
        return Err(Changed);
    }
    let mut fields = custodian
        .fields(slot, &current.fence)
        .await
        .map_err(|_| Changed)?;
    let _hold = fields.take_hold();
    let req =
        usage::authenticated(client, slot.kind(), url, fields, true).map_err(|_| Unavailable)?;
    let mut dispatch = CatalogRequestDispatch::new(gate);
    let reply = get_with_dispatch(client, req, budget, LIMIT, &mut |failure| {
        dispatch
            .observe(failure.map(crate::transport::Failure::transmission))
            .map_err(|_| LookupError::DispatchDenied)
    })
    .await
    .map_err(|_| Unavailable)?;
    if reply.status.as_u16() != 200 || !usage::is_json(&reply.headers) {
        return Err(Unavailable);
    }
    let catalog = Catalog::decode(&reply.body, &facts, observed)?;
    if let Some(old) = renewing {
        old.renew(&catalog, observed)?;
    }
    Ok(catalog)
}
