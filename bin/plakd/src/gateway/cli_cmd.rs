//! `plakd gateway` execution: the service verbs `plakd-gateway` runs,
//! against this process's homes and its `[gateway]` configuration.

use std::io::Write;
use std::path::PathBuf;

use plakd_gateway::cli::{GatewayCommand, Host};
use plakd_gateway::{AccountHome, AdminLink, Failure};

use crate::shell::services::Services;
use crate::{CliFailure, CliResult};

/// `plakd`'s side of the service verbs: the shell's homes, `[gateway]` for
/// remote verbs, the composed service and its user unit.
struct ProductHost<'a>(&'a Services);

fn failure(failure: &CliFailure) -> Failure {
    Failure::new(failure.message())
}

impl Host for ProductHost<'_> {
    fn home(&self) -> plakd_gateway::Result<AccountHome> {
        Ok(super::account_home(
            self.0.paths().map_err(|f| failure(&f))?,
        ))
    }

    fn state_home(&self) -> plakd_gateway::Result<PathBuf> {
        Ok(self
            .0
            .home()
            .state()
            .map_err(|f| failure(&f))?
            .to_path_buf())
    }

    fn link(&self) -> plakd_gateway::Result<AdminLink> {
        super::admin_link_for_cli(self.0.paths().map_err(|f| failure(&f))?).map_err(Failure::from)
    }

    fn serve(&self) -> plakd_gateway::Result<()> {
        super::serve(self.0.paths().map_err(|f| failure(&f))?).map_err(Failure::from)
    }

    fn install(&self, dry_run: bool, stdout: &mut dyn Write) -> plakd_gateway::Result<()> {
        let home = self.0.paths().map_err(|f| failure(&f))?;
        let state = self.0.home().state().map_err(|f| failure(&f))?;
        super::install::install(home, state, dry_run, stdout).map_err(Failure::from)
    }

    fn uninstall(&self) -> plakd_gateway::Result<String> {
        super::install::uninstall().map_err(Failure::from)
    }
}

pub(crate) fn execute(
    services: &Services,
    command: GatewayCommand,
    stdout: &mut dyn Write,
) -> CliResult<()> {
    plakd_gateway::cli::execute(&ProductHost(services), command, stdout).map_err(CliFailure::from)
}

/// The gateway's address and instance. A gateway that does not answer, or
/// that does not hold this home's store, is an error the doctor counts as a
/// failure.
pub(crate) fn doctor_line(services: &Services) -> Result<String, String> {
    plakd_gateway::cli::doctor_line(&ProductHost(services)).map_err(|failure| failure.to_string())
}
