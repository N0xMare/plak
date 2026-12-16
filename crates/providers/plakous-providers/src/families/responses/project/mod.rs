//! Live observation and authoritative terminal projection share one tool and replay contract.

pub(super) mod canonical;
mod core;
mod error;
pub(super) mod replay;

pub use core::{CanonicalIdSources, ProjectorLimits};
pub use error::FamilyProjectionError;
