use serde::{Deserialize, Serialize};

/// A shipper's attestation of a remotely verified child trace archive.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildArchiveReceipt {
    /// The shipper's opaque archive identifier, used as the receipt id.
    pub id: String,
    /// Lowercase hex SHA-256 of the verified archive artifact.
    pub sha256: String,
}

impl ChildArchiveReceipt {
    /// Whether both fields satisfy the bounded local receipt encoding.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.id.is_empty()
            && self.id.len() <= 512
            && !self.id.chars().any(char::is_control)
            && self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }
}

/// A bounded local record of a retired child, not an execution target.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetiredChild {
    /// The parent that received or disposed of the result.
    pub parent: String,
    /// Depth for the presentation-only tree row.
    pub depth: u8,
    /// Last attempt; earlier attempts cannot be reopened.
    pub attempt: super::AttemptId,
    /// The final attempt status, before folding the node to Closed.
    pub status: super::AttemptStatus,
    /// Unix milliseconds of attempt settlement.
    pub ended_at: u64,
    /// Stable message identity and digest, if result mail was published.
    pub mail: Option<(String, String)>,
    /// Allocator floor, even when the removed mail was the last in the tree.
    pub(super) next_message_sequence: u64,
    /// Original result digest and byte count.
    pub result: Option<(String, usize)>,
    /// The exact submitted result, bounded by the submit-result contract.
    pub output: Option<String>,
    /// Short display label for the retired child.
    pub description: String,
    /// Receipt consumed to authorize retirement, if required at preparation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<ChildArchiveReceipt>,
}
