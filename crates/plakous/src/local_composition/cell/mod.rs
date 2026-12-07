//! In-process cells: one evaluator thread per session, driving a
//! [`crate::codemode::Cell`], with the cell table, observation windows and
//! nested-call correlation the driver's session seam speaks.
//!
//! The thread owns the interpreter. Host commands reach it over a bounded
//! queue and its events come back in production order, so the session above
//! observes the same cell lifecycle whether a cell runs here or suspended in
//! a Durable Object.

mod client;
mod session;

pub(super) use client::{CellClient, NestedDeliveryOutcome};
pub(super) use session::{
    CellResponse, CellSession, CellSessionEvent, CellSessionEvents, CellStartError,
    NestedResponder, NotificationResponder, ObservationMode, WaitOutcome,
};

use std::collections::BTreeMap;

use serde_json::Value;

pub(super) use crate::codemode::{CellValue, Language, OutputItem};
use crate::codemode::{JavaScriptTool, PythonBootstrap};

/// Retained `store` values a session may hold across JavaScript cells.
const MAX_RETAINED_BYTES: usize = 8 * 1024 * 1024;

/// Per-cell bindings.
#[derive(Clone, Debug)]
pub(super) enum CellPrelude {
    /// JavaScript: the visible tools and the retained `store` map, which the
    /// session supplies.
    JavaScript {
        /// Visible tool declarations.
        tools: Vec<JavaScriptTool>,
        /// Retained session values supplied to the cell.
        stored: BTreeMap<String, Value>,
    },
    /// Python: the session's tool wrappers, on its first cell only.
    Python {
        /// Wrappers installed before the session's first cell.
        bootstrap: Option<PythonBootstrap>,
    },
    /// Python with fresh globals and these wrappers.
    PythonFresh {
        /// Wrappers for the fresh globals.
        bootstrap: PythonBootstrap,
    },
}

/// A cell's terminal.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum CellOutcome {
    /// A host bound ended the cell.
    Stopped {
        /// The bound.
        reason: CellStopReason,
    },
    /// The cell ended normally.
    Completed {
        /// The displayed value of a final Python expression.
        value: Option<String>,
        /// JavaScript `store` writes.
        stored: BTreeMap<String, Value>,
    },
    /// The cell failed.
    Failed {
        /// Model-visible error text.
        message: String,
        /// JavaScript `store` writes made before the failure.
        stored: BTreeMap<String, Value>,
        /// Whether the interpreter can no longer run cells.
        generation_lost: bool,
    },
}

/// A host bound that ended a cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CellStopReason {
    /// The total foreground execution budget expired.
    ForegroundBudget,
}
