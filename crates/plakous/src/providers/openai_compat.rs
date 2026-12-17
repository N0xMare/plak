pub use plakous_providers::routes::openai_compat::{
    ApiKey, BuildError, ChatClient, ChatProfile, Endpoint,
};

/// Connects to the endpoint a credential gateway pins for `account`.
///
/// The gateway must report this endpoint's own [`Endpoint::pin_binding`]
/// for the account, so both sides hold one exact POST URL; the relay
/// independently checks each request's URL against that pin. The bearer,
/// when the gateway holds one, stays there: the route carries a custodied
/// placeholder the gateway fills, or drops when the endpoint takes none.
///
/// # Errors
/// Returns a credential error if the account is unavailable or pins
/// another endpoint.
#[cfg(feature = "gateway-client")]
pub async fn connect_gateway(
    gateway: &crate::gateway::GatewayCustody,
    clock: std::sync::Arc<dyn plakous_model::Clock>,
    endpoint: Endpoint,
    account: &str,
) -> Result<ChatClient, BuildError> {
    use crate::gateway::custody::{
        CredentialCustodian, CredentialField, CustodySlot, CustodyStatus,
    };

    let slot = CustodySlot::new(account).map_err(|_| BuildError::Credential)?;
    let facts = gateway
        .custodian()
        .facts(&slot)
        .await
        .map_err(|_| BuildError::Credential)?;
    if facts.status != CustodyStatus::Ready
        || facts
            .wire_identity
            .get(crate::gateway::CONFIGURED_POST_BINDING)
            .map(String::as_str)
            != Some(endpoint.pin_binding().as_str())
    {
        return Err(BuildError::Credential);
    }
    let fence = facts.expected_fence().ok_or(BuildError::Credential)?;
    ChatClient::connect_custodied(
        endpoint,
        &gateway.transport(),
        CredentialField::custodied(&slot, &fence),
        fence.generation.get(),
        fence.account_binding.to_hex(),
        clock,
    )
}

#[cfg(test)]
mod tests;
