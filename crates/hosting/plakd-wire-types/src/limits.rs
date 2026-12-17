//! Mailbox capacities for protocol drivers.

/// Ordinary-lane capacity of the intent mailbox.
pub const INTENT_QUEUE_CAPACITY: usize = 64;

/// Capacity of the observation mailbox.
pub const OBSERVATION_QUEUE_CAPACITY: usize = 512;
