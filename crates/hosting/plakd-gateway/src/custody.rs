//! Local custody of the home's API keys and subscription logins.

use std::sync::Arc;

use plakous::api_key::{ApiKey, CredentialProviderTag};
use plakous::gateway::custody::CustodySlot;
use plakous::gateway::custody::{
    CustodyError, IdentityDigest, KeyHeaderForm, KeyInjection, KeySource as CustodyKeySource,
    LocalKey, LocalKeyCustodian, LocalKeyStore, UpstreamPin,
};
use plakous::gateway::server::LocalCustody;
use plakous::subscriptions::{NativeSubscriptions, SubscriptionPaths};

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

/// One API-key kind the gateway relays, with its pin table.
struct CustodiedKeyKind {
    name: &'static str,
    provider: CredentialProviderTag,
    header: &'static str,
    bearer: bool,
    pins: &'static [UpstreamPin],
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
    for kind in custodied_key_kinds() {
        custody = custody.with_kind(kind.name, Arc::clone(&custodian), kind.pins);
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
        || subscription_enabled(account.kind())
}

/// Whether `account` is an API-key kind this process relays.
pub(crate) fn custodied_api_key(account: &GatewayAccount) -> bool {
    custodied_key_kinds()
        .iter()
        .any(|kind| kind.name == account.kind())
}

fn subscription_enabled(kind: &str) -> bool {
    codex_login::serves(kind) || claude_login::serves(kind) || grok_login::serves(kind)
}

fn register_subscriptions(custody: LocalCustody, state_root: &std::path::Path) -> LocalCustody {
    let Some(subscriptions) = open_subscriptions(state_root) else {
        return custody;
    };
    let custody = codex_login::register(custody, &subscriptions);
    let custody = claude_login::register(custody, &subscriptions);
    grok_login::register(custody, &subscriptions)
}

fn open_subscriptions(state_root: &std::path::Path) -> Option<NativeSubscriptions> {
    subscription_paths(state_root)
        .ok()
        .map(NativeSubscriptions::new)
}

/// Plak's subscription store under `state_root`: `plak/subscriptions`, the
/// layout every existing gateway home already holds.
pub(crate) fn subscription_paths(
    state_root: impl Into<std::path::PathBuf>,
) -> Result<SubscriptionPaths, plakous::subscriptions::NativeSubscriptionError> {
    SubscriptionPaths::for_application(state_root, plakd_accounts::APPLICATION)
}

fn injection_for(kind: &str) -> Option<KeyInjection> {
    let kind = custodied_key_kinds()
        .into_iter()
        .find(|item| item.name == kind)?;
    Some(KeyInjection {
        provider: kind.provider,
        header: kind.header,
        form: if kind.bearer {
            KeyHeaderForm::Bearer
        } else {
            KeyHeaderForm::Raw
        },
    })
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

fn custodied_key_kinds() -> Vec<CustodiedKeyKind> {
    let mut kinds = Vec::new();
    openai_kind::push(&mut kinds);
    anthropic_kind::push(&mut kinds);
    xai_kind::push(&mut kinds);
    openrouter_kind::push(&mut kinds);
    amp_kind::push(&mut kinds);
    kinds
}

/// The Amp token: a bearer credential relayed only to the pinned Threads
/// API v2 requests at `https://ampcode.com`.
mod amp_kind {
    pub(super) fn push(kinds: &mut Vec<super::CustodiedKeyKind>) {
        kinds.push(super::CustodiedKeyKind {
            name: plakd_accounts::ServiceKey::Amp.as_str(),
            provider: plakous::api_key::CredentialProviderTag::Amp,
            header: plakous::gateway::pins::amp::AMP_CREDENTIAL_HEADERS[0],
            bearer: true,
            pins: plakous::gateway::pins::amp::AMP_UPSTREAM_PINS,
        });
    }
}

mod openai_kind {
    pub(super) fn push(kinds: &mut Vec<super::CustodiedKeyKind>) {
        kinds.push(super::CustodiedKeyKind {
            name: "openai",
            provider: plakous::api_key::CredentialProviderTag::OpenAiPlatform,
            header: plakous::gateway::pins::openai::OPENAI_API_CREDENTIAL_HEADERS[0],
            bearer: true,
            pins: plakous::gateway::pins::openai::OPENAI_API_UPSTREAM_PINS,
        });
    }
}

mod anthropic_kind {
    pub(super) fn push(kinds: &mut Vec<super::CustodiedKeyKind>) {
        kinds.push(super::CustodiedKeyKind {
            name: "anthropic",
            provider: plakous::api_key::CredentialProviderTag::AnthropicPlatform,
            header: plakous::gateway::pins::anthropic::ANTHROPIC_API_CREDENTIAL_HEADERS[0],
            bearer: false,
            pins: plakous::gateway::pins::anthropic::ANTHROPIC_API_UPSTREAM_PINS,
        });
    }
}

mod xai_kind {
    pub(super) fn push(kinds: &mut Vec<super::CustodiedKeyKind>) {
        kinds.push(super::CustodiedKeyKind {
            name: "xai-api",
            provider: plakous::api_key::CredentialProviderTag::XaiPlatform,
            header: plakous::gateway::pins::xai::XAI_API_CREDENTIAL_HEADERS[0],
            bearer: true,
            pins: plakous::gateway::pins::xai::XAI_API_UPSTREAM_PINS,
        });
    }
}

mod openrouter_kind {
    pub(super) fn push(kinds: &mut Vec<super::CustodiedKeyKind>) {
        kinds.push(super::CustodiedKeyKind {
            name: "openrouter",
            provider: plakous::api_key::CredentialProviderTag::OpenRouterPlatform,
            header: plakous::gateway::pins::openrouter::OPENROUTER_CREDENTIAL_HEADERS[0],
            bearer: true,
            pins: plakous::gateway::pins::openrouter::OPENROUTER_UPSTREAM_PINS,
        });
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

mod codex_login {
    use std::sync::Arc;

    use plakous::gateway::server::LocalCustody;
    use plakous::subscriptions::custody::SubscriptionCustodian;
    use plakous::subscriptions::{NativeProvider, NativeSubscriptions};

    pub(super) fn serves(kind: &str) -> bool {
        kind == "codex"
    }

    pub(super) fn register(
        custody: LocalCustody,
        subscriptions: &NativeSubscriptions,
    ) -> LocalCustody {
        let provider = NativeProvider::Codex;
        let subscriptions = subscriptions.clone();
        let current = SubscriptionCustodian::new(subscriptions, provider);
        custody.with_kind(
            "codex",
            Arc::new(current),
            plakous::gateway::pins::openai::CODEX_UPSTREAM_PINS,
        )
    }
}

mod claude_login {
    use std::sync::Arc;

    use plakous::gateway::server::LocalCustody;
    use plakous::subscriptions::custody::SubscriptionCustodian;
    use plakous::subscriptions::{NativeProvider, NativeSubscriptions};

    pub(super) fn serves(kind: &str) -> bool {
        kind == "claude"
    }

    pub(super) fn register(
        custody: LocalCustody,
        subscriptions: &NativeSubscriptions,
    ) -> LocalCustody {
        let provider = NativeProvider::Claude;
        let subscriptions = subscriptions.clone();
        custody.with_kind(
            "claude",
            Arc::new(SubscriptionCustodian::new(subscriptions, provider)),
            plakous::gateway::pins::anthropic::CLAUDE_UPSTREAM_PINS,
        )
    }
}

mod grok_login {
    use std::sync::Arc;

    use plakous::gateway::server::LocalCustody;
    use plakous::subscriptions::custody::SubscriptionCustodian;
    use plakous::subscriptions::{NativeProvider, NativeSubscriptions};

    pub(super) fn serves(kind: &str) -> bool {
        kind == "grok"
    }

    pub(super) fn register(
        custody: LocalCustody,
        subscriptions: &NativeSubscriptions,
    ) -> LocalCustody {
        let provider = NativeProvider::Xai;
        let subscriptions = subscriptions.clone();
        let current = SubscriptionCustodian::new(subscriptions, provider);
        custody.with_kind(
            "grok",
            Arc::new(current),
            plakous::gateway::pins::xai::SUPERGROK_UPSTREAM_PINS,
        )
    }
}
