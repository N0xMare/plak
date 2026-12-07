//! Runner-owned admission for operator terminals on the home-local runner.

use super::{CliFailure, CliResult, PlakPaths, home};

mod admission;
pub(crate) use admission::{LocalReclamation, local_reclamation};
