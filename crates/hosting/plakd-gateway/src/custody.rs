//! Local custody of the home's API keys and subscription logins.

use std::sync::Arc;

use plakous::api_key::{ApiKey, CredentialProviderTag};
use plakous::gateway::custody::CustodySlot;
use plakous::gateway::custody::{
    CustodyError, IdentityDigest, KeyHeaderForm, KeyInjection, KeySource as CustodyKeySource,
    LocalKey, LocalKeyCustodian, LocalKeyStore, UpstreamPin,
};
use plakous::gateway::server::LocalCustody;
use plakous::gateway::{AuthSpec, ROUTES};
use plakous::subscriptions::custody::SubscriptionCustodian;
use plakous::subscriptions::{NativeProvider, NativeSubscriptions, SubscriptionPaths};

use plakd_accounts::home::AccountHome;
use plakd_accounts::secrets::{self, KeySource};
use plakous::gateway::protocol::GatewayAccount;

/// Custody a host adds beside the home's API keys and subscription logins,
/// such as a configured compatible endpoint whose binding lives in the
/// host's own configuration.
pub trait CustodyExtension: Send + Sync {
    /// Registers this custody on the service's.
    fn register(&self, custody: LocalCustody) -> LocalCustody;

    /// Whether relay and facts for `account` come from this custody.
    fn custodies(&self, account: &GatewayAccount) -> bool;
}

/// The account of the operator's compatible Chat endpoint. It has no named
/// variant.
pub(crate) const OPENAI_COMPAT: &str = "openai-compat";
/// The one credential header a compatible Chat relay names.
const OPENAI_COMPAT_HEADERS: &[&str] = &["authorization"];
/// The one credential header an MCP relay names.
const MCP_HEADERS: &[&str] = &["authorization"];

/// API-key custody over `home`'s key files and environment, for gateway
/// process `instance`. `openai_compat`, when `gateway.toml` names one,
/// custodies the `openai-compat` account on that endpoint's exact POST URL;
/// each of `mcp`'s accounts custodies an MCP server's bearer on its URL.
pub(crate) fn local_custody(
    home: &AccountHome,
    instance: plakous::gateway::protocol::UuidText,
    state_root: &std::path::Path,
    openai_compat: Option<&plakous::openai_compat::Endpoint>,
    mcp: &std::collections::BTreeMap<String, String>,
    extension: Option<&dyn CustodyExtension>,
) -> LocalCustody {
    let store = Arc::new(HomeKeyStore { home: home.clone() });
    let custodian: Arc<dyn plakous::gateway::custody::CredentialCustodian> = Arc::new(
        LocalKeyCustodian::new(Arc::clone(&store) as _, injection_for),
    );
    let mut custody = LocalCustody::new(instance);
    for (kind, _, pins) in key_kinds() {
        custody = custody.with_kind(kind, Arc::clone(&custodian), pins);
    }
    if let Some(endpoint) = openai_compat {
        // The bearer is optional: a local server often takes none. The key
        // and the endpoint both bind the account fence, so a request prepared
        // for one endpoint or key is never sent to another.
        let binding = endpoint.pin_binding();
        let scope = IdentityDigest::derive(b"plak.configured-chat-key.v1", &[binding.as_bytes()]);
        let custodian = LocalKeyCustodian::new(Arc::clone(&store) as _, openai_compat_injection)
            .with_key_binding_scope(scope)
            .with_optional_key();
        custody = custody.with_exact_post(
            OPENAI_COMPAT,
            Arc::new(custodian),
            endpoint.request_url(),
            binding,
            OPENAI_COMPAT_HEADERS,
        );
    }
    for (account, url) in mcp {
        // The bearer is required, and the key and the URL both bind the
        // account fence: a request prepared for one URL or key is never
        // sent under another, and the relay reaches only this URL, by POST
        // or by the DELETE that closes an MCP session.
        let binding = plakous::gateway::mcp_pin_binding(url);
        let scope = IdentityDigest::derive(b"plak.mcp-key.v1", &[binding.as_bytes()]);
        let custodian = LocalKeyCustodian::new(Arc::clone(&store) as _, mcp_injection)
            .with_key_binding_scope(scope);
        custody = custody.with_exact_mcp(
            account.clone(),
            Arc::new(custodian),
            url.clone(),
            binding,
            MCP_HEADERS,
        );
    }
    if let Some(extension) = extension {
        custody = extension.register(custody);
    }
    register_subscriptions(custody, state_root)
}

/// Whether relay and facts for `account` come from [`local_custody`] rather
/// than the account bridge.
pub(crate) fn custodied(
    account: &GatewayAccount,
    openai_compat: bool,
    mcp: &std::collections::BTreeMap<String, String>,
    extension: Option<&dyn CustodyExtension>,
) -> bool {
    extension.is_some_and(|extension| extension.custodies(account))
        || (openai_compat && account.as_str() == OPENAI_COMPAT)
        || mcp.contains_key(account.as_str())
        || custodied_api_key(account)
        || subscription_kinds().any(|(kind, ..)| kind == account.kind())
}

/// Whether `account` is an API-key kind this process relays.
pub(crate) fn custodied_api_key(account: &GatewayAccount) -> bool {
    key_kinds().iter().any(|(name, ..)| *name == account.kind())
}

fn register_subscriptions(mut custody: LocalCustody, state_root: &std::path::Path) -> LocalCustody {
    let Ok(paths) = subscription_paths(state_root) else {
        return custody;
    };
    let subscriptions = NativeSubscriptions::new(paths);
    for (kind, provider, pins) in subscription_kinds() {
        let custodian = SubscriptionCustodian::new(subscriptions.clone(), provider);
        custody = custody.with_kind(kind, Arc::new(custodian), pins);
    }
    custody
}

/// Plak's subscription store under `state_root`: `plak/subscriptions`, the
/// layout every existing gateway home already holds.
pub(crate) fn subscription_paths(
    state_root: impl Into<std::path::PathBuf>,
) -> Result<SubscriptionPaths, plakous::subscriptions::NativeSubscriptionError> {
    SubscriptionPaths::for_application(state_root, plakd_accounts::APPLICATION)
}

fn injection_for(kind: &str) -> Option<KeyInjection> {
    key_kinds()
        .into_iter()
        .find_map(|(name, injection, _)| (name == kind).then_some(injection))
}

fn openai_compat_injection(kind: &str) -> Option<KeyInjection> {
    (kind == OPENAI_COMPAT).then_some(KeyInjection {
        provider: CredentialProviderTag::OpenAiCompat,
        header: OPENAI_COMPAT_HEADERS[0],
        form: KeyHeaderForm::Bearer,
    })
}

fn mcp_injection(kind: &str) -> Option<KeyInjection> {
    secrets::is_mcp_key_account(kind).then_some(KeyInjection {
        provider: CredentialProviderTag::Mcp,
        header: MCP_HEADERS[0],
        form: KeyHeaderForm::Bearer,
    })
}

/// Each API-key route's account kind once, in registry order, with the
/// header its key fills and its pin table; then the Amp token, relayed only
/// to the pinned Threads API v2 requests at `https://ampcode.com`.
fn key_kinds() -> Vec<(&'static str, KeyInjection, &'static [UpstreamPin])> {
    let mut kinds: Vec<(&'static str, KeyInjection, &'static [UpstreamPin])> = Vec::new();
    for spec in ROUTES {
        let AuthSpec::ApiKey { header: form } = spec.auth else {
            continue;
        };
        let (Some(provider), Some(header)) =
            (key_provider(spec.account_kind), spec.auth.key_header())
        else {
            continue;
        };
        if kinds.iter().all(|(name, ..)| *name != spec.account_kind) {
            let injection = KeyInjection {
                provider,
                header,
                form,
            };
            kinds.push((spec.account_kind, injection, spec.pins));
        }
    }
    let amp = KeyInjection {
        provider: CredentialProviderTag::Amp,
        header: plakous::gateway::pins::amp::AMP_CREDENTIAL_HEADERS[0],
        form: KeyHeaderForm::Bearer,
    };
    kinds.push((
        plakd_accounts::ServiceKey::Amp.as_str(),
        amp,
        plakous::gateway::pins::amp::AMP_UPSTREAM_PINS,
    ));
    kinds
}

/// The generation tag an API-key account kind's key mints.
fn key_provider(kind: &str) -> Option<CredentialProviderTag> {
    Some(match kind {
        "openai" => CredentialProviderTag::OpenAiPlatform,
        "anthropic" => CredentialProviderTag::AnthropicPlatform,
        "xai-api" => CredentialProviderTag::XaiPlatform,
        "openrouter" => CredentialProviderTag::OpenRouterPlatform,
        _ => return None,
    })
}

/// Each subscription route's account kind with its login and pin table.
fn subscription_kinds()
-> impl Iterator<Item = (&'static str, NativeProvider, &'static [UpstreamPin])> {
    ROUTES
        .iter()
        .filter(|spec| matches!(spec.auth, AuthSpec::OAuth(_)))
        .filter_map(|spec| {
            Some((
                spec.account_kind,
                native_provider(spec.account_kind)?,
                spec.pins,
            ))
        })
}

/// The subscription login an account kind holds, if any.
pub(crate) fn native_provider(kind: &str) -> Option<NativeProvider> {
    match kind {
        "codex" => Some(NativeProvider::Codex),
        "claude" => Some(NativeProvider::Claude),
        "grok" => Some(NativeProvider::Xai),
        _ => None,
    }
}

struct HomeKeyStore {
    home: AccountHome,
}

impl LocalKeyStore for HomeKeyStore {
    fn key(&self, slot: &CustodySlot) -> Result<Option<LocalKey>, CustodyError> {
        let account = slot.as_str();
        if !secrets::is_api_key_account(account) {
            return Err(CustodyError::UnknownAccount);
        }
        let status = secrets::key_status(&self.home, account).map_err(|_| CustodyError::Store)?;
        let source = match status.source {
            KeySource::Missing => return Ok(None),
            KeySource::Env => CustodyKeySource::Environment,
            KeySource::File => CustodyKeySource::File,
        };
        let value = secrets::resolve_api_key(&self.home, account)
            .map_err(|_| CustodyError::Store)?
            .ok_or(CustodyError::Store)?;
        let key = ApiKey::new(value).map_err(|_| CustodyError::Store)?;
        Ok(Some(LocalKey {
            key,
            source,
            env_var: status.env_var.map(str::to_owned),
        }))
    }
}
