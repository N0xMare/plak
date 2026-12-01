use super::{Arc, CliFailure, CliResult, Credentials};
use crate::hosted::platform::UnavailableCredentials;
impl Credentials for UnavailableCredentials {
    fn openai(
        &self,
        _account: &crate::hosted::account::AccountRef,
    ) -> CliResult<Arc<plakous::openai::OpenAiKeySource>> {
        Err(CliFailure::new("OpenAI API key is unavailable"))
    }
}
