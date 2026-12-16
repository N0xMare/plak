//! Live observation and authoritative terminal projection share one tool and replay contract.

pub(super) mod canonical;
mod core;
mod error;
pub(super) mod replay;

pub use core::{CanonicalIdSources, ProjectorLimits};
pub(in crate::families::responses) use core::{
    ProjectedBlock, ProjectedItemKind, ProjectorPolicy, ReasoningEmitMode, ResponseProjectorCore,
    ToolArgsFinishPolicy,
};
pub use error::FamilyProjectionError;
