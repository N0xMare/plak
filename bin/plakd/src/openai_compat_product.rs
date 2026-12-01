//! Product configuration and exact credential custody for compatible Chat.

use std::num::NonZeroU32;

use plakous::gateway::custody::{
    CredentialCustodian as _, CredentialField, CustodySlot, CustodyStatus,
};
use plakous::model::{ConfiguredLanguageModel, ConfiguredTool, LocalDurabilityDisposition};
use plakous::openai_compat::{ChatClient, ChatProfile, Endpoint};

use crate::home::paths::PlakPaths;
use crate::{CliFailure, CliFailureKind, CliResult, product_config::ProductConfig};

pub(crate) const DEFAULT_OUTPUT_TOKENS: u32 = 4096;
pub(crate) const DEFAULT_PROFILE: ChatProfile = ChatProfile {
    reasoning_field: false,
    strict_tool_schemas: false,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Settings {
    pub(crate) base_url: Option<String>,
    pub(crate) api_key_secret: Option<String>,
    pub(crate) context_window: Option<i64>,
    pub(crate) max_output_tokens: Option<NonZeroU32>,
    pub(crate) reasoning_field: Option<bool>,
    pub(crate) strict_tool_schemas: Option<bool>,
}

impl Settings {
    fn output_bound(&self) -> NonZeroU32 {
        self.max_output_tokens
            .unwrap_or(NonZeroU32::new(DEFAULT_OUTPUT_TOKENS).unwrap_or(NonZeroU32::MIN))
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self
            .context_window
            .is_some_and(|window| window <= i64::from(self.output_bound().get()))
        {
            return Err(format!(
                "openai_compat.context_window must exceed max_output_tokens (default {DEFAULT_OUTPUT_TOKENS})"
            ));
        }
        Ok(())
    }
}

pub(crate) const ACCOUNT: &str = "openai-compat";
pub(crate) const HEADERS: &[&str] = &["authorization"];

impl Settings {
    pub(crate) fn pin(&self) -> Option<(String, String, &str)> {
        let secret = self.api_key_secret.as_deref()?;
        let url = self.endpoint().ok()?.request_url();
        let binding = plakous::model::sha256_hex(&[
            b"plak.configured-chat-custody.v1",
            url.as_bytes(),
            b"\0",
            secret.as_bytes(),
        ]);
        Some((url, binding, secret))
    }

    fn endpoint(&self) -> CliResult<Endpoint> {
        Endpoint::parse(self.base_url.as_deref().ok_or_else(|| {
            CliFailure::classified(
                CliFailureKind::Usage,
                "set openai_compat.base_url in the home config",
            )
        })?)
        .map_err(failure)
    }

    fn window(&self) -> CliResult<u64> {
        self.context_window
            .and_then(|window| u64::try_from(window).ok())
            .ok_or_else(|| {
                CliFailure::classified(
                    CliFailureKind::Usage,
                    "set openai_compat.context_window for the selected model",
                )
            })
    }

    async fn connect(&self, custody: &crate::gateway::HostCustody) -> CliResult<ChatClient> {
        let endpoint = self.endpoint()?;
        if self.api_key_secret.is_none() {
            return ChatClient::connect(endpoint, None).map_err(failure);
        }
        let refused = || {
            CliFailure::classified(
                CliFailureKind::Auth,
                "openai-compat bearer is unavailable or its exact gateway binding changed",
            )
        };
        let (_, binding, _) = self.pin().ok_or_else(refused)?;
        let gateway = custody.gateway().ok_or_else(refused)?;
        let slot = CustodySlot::new(ACCOUNT).map_err(|_| refused())?;
        let facts = gateway
            .custodian()
            .facts(&slot)
            .await
            .map_err(|_| refused())?;
        let fence = facts.expected_fence().ok_or_else(refused)?;
        if facts.status != CustodyStatus::Ready
            || facts
                .wire_identity
                .get(plakous::gateway::server::CONFIGURED_POST_BINDING)
                != Some(&binding)
        {
            return Err(refused());
        }
        ChatClient::connect_custodied(
            endpoint,
            &gateway.transport(),
            CredentialField::custodied(&slot, &fence),
            fence.generation.get(),
            fence.account_binding.to_hex(),
        )
        .map_err(failure)
    }
}

pub(crate) fn ready(config: &ProductConfig, custody: &crate::gateway::HostCustody) -> bool {
    if config.openai_compat.window().is_err() || config.openai_compat.endpoint().is_err() {
        return false;
    }
    if config.openai_compat.api_key_secret.is_none() {
        return true;
    }
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                plakous::application::ApplicationExecutor::new()
                    .and_then(|executor| executor.block_on(config.openai_compat.connect(custody)))
                    .is_ok_and(|result| result.is_ok())
            })
            .join()
            .unwrap_or(false)
    })
}

pub(crate) async fn configure(
    paths: &PlakPaths,
    custody: &crate::gateway::HostCustody,
    model: &str,
    tools: Vec<ConfiguredTool>,
) -> CliResult<ConfiguredLanguageModel> {
    let config = ProductConfig::load(paths).map_err(CliFailure::new)?;
    let settings = &config.openai_compat;
    let window = settings.window()?;
    settings
        .connect(custody)
        .await?
        .configure(
            model,
            window,
            settings.output_bound(),
            ChatProfile {
                reasoning_field: settings
                    .reasoning_field
                    .unwrap_or(DEFAULT_PROFILE.reasoning_field),
                strict_tool_schemas: settings
                    .strict_tool_schemas
                    .unwrap_or(DEFAULT_PROFILE.strict_tool_schemas),
            },
            tools,
            LocalDurabilityDisposition::DurableRequired,
        )
        .map_err(failure)
}

fn failure(error: impl std::fmt::Display) -> CliFailure {
    CliFailure::classified(CliFailureKind::Agent, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_admits_exported_settings_and_rejects_invalid_overrides() -> Result<(), String> {
        let text = r#"
[openai_compat]
base_url = "http://127.0.0.1:8080/v1"
api_key_secret = "local-inference"
context_window = 16384
max_output_tokens = 512
reasoning_field = true
strict_tool_schemas = false
"#;
        let parsed = ProductConfig::parse(text)?;
        parsed.validate()?;
        assert_eq!(parsed, ProductConfig::parse(&parsed.render())?);
        assert_eq!(parsed.openai_compat.context_window, Some(16_384));
        assert_eq!(parsed.openai_compat.reasoning_field, Some(true));
        assert_eq!(parsed.openai_compat.strict_tool_schemas, Some(false));
        for row in [
            "base_url = \"http://192.168.0.2/v1\"",
            "context_window = 0",
            "max_output_tokens = 4294967296",
            "reasoning_field = \"true\"",
            "api_key = \"unexpected\"",
        ] {
            assert!(
                ProductConfig::parse(&format!("[openai_compat]\n{row}")).is_err(),
                "{row}"
            );
        }
        let invalid = ProductConfig::parse(&text.replace("16384", "512"))?;
        assert!(invalid.validate().is_err());
        Ok(())
    }
}
