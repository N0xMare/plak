//! Product-owned API-key sources. Every attempt resolves the selected key anew.
use crate::home::paths::PlakPaths;
use std::sync::Arc;
mod anthropic;
mod openai;
mod xai;

#[derive(Clone)]
pub(crate) struct ProductPlatformCredentials {
    paths: PlakPaths,
    custody: crate::gateway::HostCustody,
}
impl plakous_hosted::platform::PlatformCredentials for ProductPlatformCredentials {
    fn configured_chat<'a>(
        &'a self,
        account: &'a plakous_hosted::account::AccountRef,
        model: &'a str,
        tools: Vec<plakous::model::ConfiguredTool>,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = crate::CliResult<plakous::model::ConfiguredLanguageModel>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            if account.as_str() != crate::openai_compat_product::ACCOUNT {
                return Err(
                    plakous_hosted::capabilities::AccountAdmissionError::AccountTargetMismatch {
                        account: account.to_string(),
                    }
                    .into(),
                );
            }
            crate::openai_compat_product::configure(&self.paths, &self.custody, model, tools).await
        })
    }
}

impl ProductPlatformCredentials {
    pub(crate) fn shared(paths: &PlakPaths, custody: crate::gateway::HostCustody) -> Arc<Self> {
        Arc::new(Self {
            paths: paths.clone(),
            custody,
        })
    }
    fn key(&self, account: &plakous_hosted::account::AccountRef) -> Result<String, String> {
        crate::home::secrets::resolve_api_key(&self.paths, account.as_str())?
            .ok_or_else(|| format!("{account} API key is unavailable"))
    }

    fn require_account(
        &self,
        account: &plakous_hosted::account::AccountRef,
        vertical: plakous_hosted::account::Vertical,
    ) -> plakous_hosted::CliResult<()> {
        if account.vertical() != vertical {
            return Err(
                plakous_hosted::capabilities::AccountAdmissionError::AccountTargetMismatch {
                    account: account.to_string(),
                }
                .into(),
            );
        }
        if self.gateway().is_some() {
            return Ok(());
        }
        crate::home::secrets::require_api_key(&self.paths, account.as_str())
    }

    fn gateway(&self) -> Option<&plakous::gateway::GatewayCustody> {
        self.custody.gateway()
    }

    fn route_custody(&self) -> plakous::custody::Custody {
        self.custody.route_custody()
    }
}
