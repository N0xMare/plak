//! V3 single-use reservations and live delivery controls.

use super::{GatewayAccount, HexDigest, UuidText};

/// Optional v3 relay header, carrying `instance.id`. Never log its value.
pub const TRANSMISSION_HEADER: &str = "plak-gateway-transmission";
/// Starting encoded byte offset, echoed on successful attach.
pub const CURSOR_HEADER: &str = "plak-gateway-cursor";

/// The immutable scope of a reservation.
#[derive(Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reserve {
    /// Account covered by the caller's relay scope.
    pub account: GatewayAccount,
    /// Operation id in the relay envelope.
    pub operation: UuidText,
    /// Attempt in the relay envelope.
    pub attempt: u32,
    /// SHA-256 over the literal `plak-gateway-v3-relay-scope` and, in order,
    /// the exact method, URL, lowercase account-binding hex and 8-byte
    /// big-endian credential generation. Each part after the literal is
    /// prefixed with its 8-byte big-endian length.
    pub relay_scope: HexDigest,
    /// Original absolute producer deadline (Unix milliseconds).
    pub deadline_unix_ms: u64,
}

/// A live transmission identity, not authorization by itself.
#[derive(Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transmission {
    /// Gateway instance.
    pub instance: UuidText,
    /// Server-issued, single-use id.
    pub id: UuidText,
}

/// Attaches to a live transmission.
#[derive(Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attach {
    /// Original identity.
    pub transmission: Transmission,
    /// Byte offset at a complete encoded-frame boundary.
    pub cursor: u64,
}

/// Result of an authenticated explicit cancellation.
#[derive(Clone, Copy, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cancelled {
    /// Cancel consumed an unclaimed reservation; no upstream send is possible.
    NotStarted,
    /// The reservation had already been claimed; cancellation proves nothing.
    Claimed,
}
