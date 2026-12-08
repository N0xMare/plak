//! The host protocol between a hosted Plakous session and whoever drives it.
//!
//! One vocabulary crosses every hosted seam:
//!
//! * [`SessionIntent`] in and [`SessionObservation`] out, with the immutable
//!   [`views`] an observation carries and the [`selection`] enums both share;
//! * the [`limits`] the host and its clients agree on;
//! * framed wire v2 in [`wire`], which the hosted Home speaks to its clients.
//!   The current [`wire::WIRE_VERSION`] must match exactly, without
//!   negotiation;
//! * the [`topology`] request/receipt shapes and the tree, node, attempt and
//!   workspace row vocabularies serialized into tree snapshots and tool
//!   receipts. [`topology::TopologyErrorCode`] is the closed refusal
//!   vocabulary; its wire spelling is `snake_case`.
//!
//! This crate holds every type that crosses those seams and nothing that
//! decides what to do about one: dispatch, the tree runtime, the session
//! store, and the presentation projection live above it. A driver with
//! product traffic of its own (settings, an overlay) threads it through the
//! [`ProtocolExtension`] slot; the protocol carries it and never reads it.

#![deny(
    missing_docs,
    rustdoc::broken_intra_doc_links,
    rustdoc::private_intra_doc_links
)]

pub mod intent;
pub mod limits;
pub mod notice_remedy;
pub mod observation;
pub mod refusal;
pub mod selection;
pub mod status;
pub mod topology;
pub mod views;
pub mod wire;

pub use intent::{
    ApprovalChoice, Core, Draft, DraftImage, Never, ObservationExtension, ProtocolExtension,
    SessionIntent, labelled_chip,
};
pub use observation::{
    ContentObservation, ContextCapacityRecovery, ModelRetryNotice, PendingContinuation,
    QueueDrainState, QueueItem, SessionObservation, TurnLifecycle, TurnPhase,
};
pub use selection::{CompositionSelection, ProtocolSelection};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod wire_identity_goldens;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod round_trip_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod wire_serde_tests;

/// Host facts that determine a node's prompt completion channel, not its tool grants.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PromptHostFacts {
    /// True when this node's host starts a new turn on the node's tracked work:
    /// an attached root with continuation enabled, and every child of the
    /// product's agent tree. False for JSONL roots and embedders without a
    /// wake loop.
    pub host_wakes: bool,
}
