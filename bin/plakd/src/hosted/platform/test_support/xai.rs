use super::{Arc, CliResult, Credentials};
use crate::hosted::CliFailure;
use crate::hosted::platform::UnavailableCredentials;
impl Credentials for UnavailableCredentials {
    fn xai(
        &self,
        _account: &crate::hosted::account::AccountRef,
    ) -> CliResult<Arc<plakous::xai::XaiPlatformKeySource>> {
        Err(CliFailure::new("xAI API key is unavailable"))
    }
}
