//! The binding a new session is seeded with.

use crate::hosted::error::{CliFailure, CliFailureKind, CliResult};
use crate::product_config;
use crate::store::sessions as product_sessions;

/// Seeds a new session from the root template. A direct API account binds the
/// composition `platform::api_composition` decides for its model, as
/// `plakd run` does; with no model the composition stays unresolved.
/// Every build supports both Git and JJ checkouts, so the binding never
/// inspects the workspace.
pub fn seed_new_session_binding(
    record: &mut product_sessions::SessionRecord,
    config: &product_config::ProductConfig,
) -> CliResult<()> {
    record.account = config.default_account().map(str::to_owned);
    record.model = config.default_model().map(str::to_owned);
    validate_new_session_binding(record)?;
    if record.account.as_deref() == Some("openrouter") {
        record.effort = None;
    } else {
        record.effort = config.default_effort().map(str::to_owned);
    }
    record.composition =
        config.composition_for_tuple(record.account.as_deref(), record.model.as_deref());
    if record.account.as_deref() == Some("openrouter")
        && record.composition == product_config::ProductCompositionSelection::FollowCatalog
    {
        record.composition = product_config::ProductCompositionSelection::Direct;
    }
    if let Some(provider) = record
        .account
        .as_deref()
        .and_then(crate::hosted::binding::PlatformProvider::for_account)
    {
        record.target_selection = product_config::ProductTargetSelection::Platform { provider };
        resolve_api_composition(record, provider)?;
    } else if record.account.as_deref() == Some("openrouter") {
        record.target_selection = product_config::ProductTargetSelection::OpenRouter {
            wire: product_config::ProductWireBinding::resolve(config.default_protocol()),
            routing: product_config::ProductOpenRouterRoutingSelection::GatewayManaged,
        };
    } else {
        record.target_selection =
            product_config::ProductTargetSelection::for_native_service_tier(config.default_extra())
                .ok_or_else(|| {
                    CliFailure::classified(CliFailureKind::Usage, "invalid native service tier")
                })?;
    }
    Ok(())
}

/// Binds the composition the product's API table admits for the record's
/// model; an inadmissible selection is refused, never substituted.
pub(crate) fn resolve_api_composition(
    record: &mut product_sessions::SessionRecord,
    provider: crate::hosted::binding::PlatformProvider,
) -> CliResult<()> {
    let Some(model) = record.model.as_deref() else {
        return Ok(());
    };
    record.composition =
        crate::hosted::platform::api_composition(provider, model, record.composition).map_err(
            |error| {
                CliFailure::classified(
                    CliFailureKind::Usage,
                    format!("{}: {error}", provider.account()),
                )
            },
        )?;
    Ok(())
}

fn validate_new_session_binding(record: &product_sessions::SessionRecord) -> CliResult<()> {
    if let (Some(account), Some(model)) = (record.account.as_deref(), record.model.as_deref()) {
        crate::commands::support::admit_account_model(account, model).map_err(|error| {
            CliFailure::classified(
                CliFailureKind::Usage,
                format!("invalid root binding: {error}; {}", ROOT_BINDING_REMEDY),
            )
        })?;
    }
    Ok(())
}

/// A construction refusal never grants permission to edit the user's defaults.
pub(crate) const ROOT_BINDING_REMEDY: &str = "select a valid root template with `plakd config set root.agent <template>`; config.toml was not changed";
