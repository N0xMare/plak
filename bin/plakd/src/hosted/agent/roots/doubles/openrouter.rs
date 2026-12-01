use super::{Arc, CliResult, NoOpenRouterCredential};

impl crate::hosted::openrouter::OpenRouterCredentials for NoOpenRouterCredential {
    fn key_label(&self, _account: &crate::hosted::account::AccountRef) -> CliResult<String> {
        Err(crate::hosted::CliFailure::new(
            "OpenRouter API key is unavailable",
        ))
    }

    fn preflight(&self, _account: &crate::hosted::account::AccountRef) -> CliResult<()> {
        Err(crate::hosted::CliFailure::new(
            "OpenRouter API key is unavailable",
        ))
    }

    fn source(
        &self,
        _account: &crate::hosted::account::AccountRef,
    ) -> CliResult<Arc<plakous::openrouter::OpenRouterKeySource>> {
        Err(crate::hosted::CliFailure::new(
            "OpenRouter API key is unavailable",
        ))
    }
}
