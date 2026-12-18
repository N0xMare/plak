//! Agent-owned supervision for dispatched tool futures.

use std::future::Future;
use std::pin::Pin;

use plakous_tools::{ToolOutcome, ToolRuntimeError};

/// One dispatched tool future, owned by its [`ExecutorToolTaskOwner`].
pub(crate) type ToolTaskFuture =
    Pin<Box<dyn Future<Output = Result<ToolOutcome, ToolRuntimeError>> + Send + 'static>>;

/// An owner's tasks at one point in time.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ToolTaskOwnerStatus {
    active: usize,
    closed: bool,
}

impl ToolTaskOwnerStatus {
    /// Whether the owner refuses every new task.
    pub(crate) const fn is_closed(self) -> bool {
        self.closed
    }

    /// Whether every task the owner started has ended.
    pub(crate) const fn is_drained(self) -> bool {
        self.active == 0
    }
}

mod executor;
pub(crate) use executor::ExecutorToolTaskOwner;

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
#[cfg(not(target_arch = "wasm32"))]
mod tests;
