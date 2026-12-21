//! Allowance reads return the held account's usage observation. API-key kinds
//! other than OpenRouter have no provider allowance endpoint.

use plakd_accounts::AccountRef;
use plakd_accounts::home::AccountHome;
use plakous::gateway::protocol::admin::AdminResponse;
use plakous::gateway::protocol::{BoundedText, GatewayAccount};
use plakous::model::{SubscriptionUsageRead, SubscriptionUsageUnavailable, Timestamp};

/// OpenRouter's key usage for an OpenRouter account; no other API-key kind
/// has a provider allowance endpoint.
pub(super) async fn read(home: &AccountHome, account: &GatewayAccount) -> AdminResponse {
    let Some(client) = openrouter_client(home, account) else {
        return not_observed(account);
    };
    let Ok(usage) = client.key_usage().await else {
        return allowance(account, None, None, bounded("provider-rejected"));
    };
    let view = serde_json::json!({
        "limit": usage.limit(),
        "limit_remaining": usage.limit_remaining(),
        "limit_reset": usage.limit_reset(),
        "usage": usage.usage(),
        "usage_daily": usage.usage_daily(),
        "usage_weekly": usage.usage_weekly(),
        "usage_monthly": usage.usage_monthly(),
        "is_free_tier": usage.is_free_tier(),
        "include_byok_in_limit": usage.include_byok_in_limit(),
    });
    allowance(
        account,
        Some(unix_ms(usage.observed_at())),
        Some(view),
        None,
    )
}

fn openrouter_client(
    home: &AccountHome,
    account: &GatewayAccount,
) -> Option<plakous::openrouter::OpenRouterChatClient> {
    use plakous::openrouter::{OpenRouterChatClient, OpenRouterRetentionPolicy};
    let parsed = account
        .as_str()
        .parse::<AccountRef>()
        .ok()
        .filter(|parsed| parsed.vertical() == plakd_accounts::Vertical::OpenRouter)?;
    let value = plakd_accounts::secrets::resolve_api_key(home, account.as_str()).ok()??;
    let key = plakous::openrouter::ApiKey::new(value).ok()?;
    let source = plakous::openrouter::static_openrouter_api_key_source(
        key,
        "plak.openrouter",
        parsed.source_authority("plak.product-secrets.openrouter.v1"),
    )
    .ok()?;
    OpenRouterChatClient::connect_with_retention(
        std::sync::Arc::new(source),
        OpenRouterRetentionPolicy::gateway_default(),
    )
    .ok()
}

fn allowance(
    account: &GatewayAccount,
    observed_at_unix_ms: Option<u64>,
    view: Option<serde_json::Value>,
    unavailable: Option<BoundedText<64>>,
) -> AdminResponse {
    AdminResponse::Allowance {
        account: account.clone(),
        observed_at_unix_ms,
        view,
        unavailable,
    }
}

pub(super) fn not_observed(account: &GatewayAccount) -> AdminResponse {
    allowance(account, None, None, bounded("not-observed"))
}

pub(super) fn subscription(account: &GatewayAccount, read: SubscriptionUsageRead) -> AdminResponse {
    let (observed_at, view, unavailable) = match read {
        SubscriptionUsageRead::Snapshot(ref snapshot) => {
            let observed_at = unix_ms(snapshot.observed_at());
            let Some(vertical) = account
                .as_str()
                .parse::<AccountRef>()
                .ok()
                .and_then(|parsed| plakd_accounts::usage::usage_vertical(&parsed))
            else {
                return not_observed(account);
            };
            let view =
                serde_json::to_value(plakd_accounts::usage::project_native(vertical, snapshot))
                    .ok();
            let unavailable = view.is_none().then(|| bounded("unavailable")).flatten();
            (observed_at, view, unavailable)
        }
        SubscriptionUsageRead::Unavailable {
            observed_at,
            reason,
        } => (
            unix_ms(observed_at),
            None,
            bounded(unavailable_reason(reason)),
        ),
    };
    allowance(account, Some(observed_at), view, unavailable)
}

fn unavailable_reason(reason: SubscriptionUsageUnavailable) -> &'static str {
    use SubscriptionUsageUnavailable as U;
    use plakous::model::SubscriptionUsageCredentialState as C;
    match reason {
        U::NotConnected => "not-connected",
        U::CredentialState(state) => match state {
            C::RefreshRequired => "refresh-required",
            C::Quarantined => "quarantined",
            C::Revoked => "revoked",
            C::LoginRequired => "login-required",
            C::WrittenByNewerBuild => "written-by-newer-build",
        },
        U::Busy => "busy",
        U::LocalState => "local-state",
        U::Unauthorized => "unauthorized",
        U::RateLimited => "rate-limited",
        U::ProviderUnavailable => "provider-unavailable",
        U::Transport(_) => "transport",
        U::InvalidResponse => "invalid-response",
        U::Stale => "stale",
        U::AccountChanged => "account-changed",
        U::Unqualified => "not-observed",
    }
}

fn unix_ms(at: Timestamp) -> u64 {
    at.seconds()
        .saturating_mul(1000)
        .saturating_add(u64::from(at.nanoseconds()) / 1_000_000)
}

fn bounded(text: &str) -> Option<BoundedText<64>> {
    BoundedText::new(text.to_owned()).ok()
}
