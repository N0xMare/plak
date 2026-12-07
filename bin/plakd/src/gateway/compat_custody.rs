//! The configured compatible Chat endpoint's key, which the gateway relays
//! to the one exact URL `config.toml` pins.

use std::sync::Arc;

use plakous::api_key::{ApiKey, CredentialProviderTag};
use plakous::gateway::custody::{
    CustodyError, CustodySlot, IdentityDigest, KeyHeaderForm, KeyInjection,
    KeySource as CustodyKeySource, LocalKey, LocalKeyCustodian, LocalKeyStore,
};
use plakous::gateway::protocol::GatewayAccount;
use plakous::gateway::server::LocalCustody;

use crate::home::paths::PlakPaths;
use crate::home::secrets;
use crate::openai_compat_product::{ACCOUNT, HEADERS};
use crate::product_config::ProductConfig;

pub(super) struct CompatCustody {
    home: PlakPaths,
}

impl CompatCustody {
    pub(super) const fn new(home: PlakPaths) -> Self {
        Self { home }
    }
}

impl plakd_gateway::custody::CustodyExtension for CompatCustody {
    fn register(&self, custody: LocalCustody) -> LocalCustody {
        let Ok(config) = ProductConfig::load_home_file(&self.home) else {
            return custody;
        };
        let Some((url, binding, secret)) = config.openai_compat.pin() else {
            return custody;
        };
        let store = Arc::new(ConfiguredChatKey {
            home: self.home.clone(),
            secret: secret.to_owned(),
            binding: binding.clone(),
        });
        let scope = IdentityDigest::derive(b"plak.configured-chat-key.v1", &[binding.as_bytes()]);
        let custodian = Arc::new(
            LocalKeyCustodian::new(store, configured_chat_injection).with_key_binding_scope(scope),
        );
        custody.with_exact_post(ACCOUNT, custodian, url, binding, HEADERS)
    }

    fn custodies(&self, account: &GatewayAccount) -> bool {
        account.kind() == ACCOUNT
    }
}

struct ConfiguredChatKey {
    home: PlakPaths,
    secret: String,
    binding: String,
}

fn configured_chat_injection(kind: &str) -> Option<KeyInjection> {
    (kind == ACCOUNT).then_some(KeyInjection {
        provider: CredentialProviderTag::OpenAiCompat,
        header: "authorization",
        form: KeyHeaderForm::Bearer,
    })
}

impl LocalKeyStore for ConfiguredChatKey {
    fn key(&self, slot: &CustodySlot) -> Result<Option<LocalKey>, CustodyError> {
        if slot.as_str() != ACCOUNT {
            return Err(CustodyError::UnknownAccount);
        }
        let config = ProductConfig::load_home_file(&self.home).map_err(|_| CustodyError::Store)?;
        if config
            .openai_compat
            .pin()
            .is_none_or(|(_, binding, _)| binding != self.binding)
        {
            return Ok(None);
        }
        secrets::read_named_secret(&self.home, &self.secret)
            .map_err(|_| CustodyError::Store)?
            .map(|secret| {
                Ok(LocalKey {
                    key: ApiKey::new(secret.expose_secret()).map_err(|_| CustodyError::Store)?,
                    source: CustodyKeySource::File,
                    env_var: None,
                })
            })
            .transpose()
    }
}
