pub fn surface_is_nameable() {
    let review_due_dates: [u64; 4] = [
        plakous::openai::OPENAI_PLATFORM_MODEL_MANIFEST_REVIEW_DUE_AT_UNIX_SECONDS,
        plakous::xai::XAI_PLATFORM_REVIEW_DUE_AT_UNIX_SECONDS,
        plakous::openrouter::OPENROUTER_CHAT_REVIEW_DUE_AT,
        plakous::anthropic::ANTHROPIC_PLATFORM_ADMISSION_REVIEW_DUE_AT_UNIX_SECONDS,
    ];
    assert!(review_due_dates.into_iter().all(|expiry| expiry > 0));
    use plakous::anthropic::{AnthropicMessagesDialect, AnthropicPlatformModelConfig};
    use plakous::openai::{CodexSubscriptionRouteConfig, OpenAiLanguageModel};
    use plakous::openrouter::{OpenRouterChatClient, OpenRouterRetentionPolicy};
    use plakous::xai::{XaiGrokSubscriptionRoute, XaiLanguageModel};

    fn name<T: ?Sized>() {
        let _ = std::any::type_name::<T>();
    }
    name::<AnthropicMessagesDialect>();
    name::<AnthropicPlatformModelConfig>();
    let _: u32 = plakous::anthropic::claude_max_output_tokens("claude-sonnet-5");
    name::<CodexSubscriptionRouteConfig>();
    name::<OpenAiLanguageModel>();
    name::<OpenRouterChatClient>();
    let _ = OpenRouterChatClient::list_models;
    let _ = plakous::openai_compat::Endpoint::parse;
    let _ = plakous::openai_compat::ChatClient::connect;
    let _ = plakous::openai_compat::ChatClient::configure;
    name::<plakous::openai_compat::ChatProfile>();
    name::<OpenRouterRetentionPolicy>();
    name::<XaiGrokSubscriptionRoute>();
    name::<XaiLanguageModel>();
}

// Caller-owned labels and keys are supported; execution bindings remain provider-owned.
#[allow(dead_code)]
pub fn xai_platform_credential_source_surface() -> Result<(), Box<dyn std::error::Error>> {
    use plakous::xai::{ApiKey, XaiPlatformApiKeyAuthority};

    let authority = XaiPlatformApiKeyAuthority::new("fixture-account", "fixture-source", 1)?;
    let key = ApiKey::new("synthetic-compile-contract-key")?;
    let grant = key.generation_grant(
        plakous::api_key::CredentialProviderTag::XaiPlatform,
        authority.clone(),
    );
    assert_eq!(grant.authority(), &authority);
    Ok(())
}
