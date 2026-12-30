//! What the running turn's current model reply has said, for the turn that
//! ends without that reply: the runtime commits no part of it.

use std::collections::VecDeque;

use crate::hosted::cloud::tree::UnfinishedReply;
use crate::hosted::sessions::{TRANSCRIPT_TRUNCATION_MARKER, json_tail};

/// The most of a reply that is kept, its end, as bytes of JSON string
/// (including quotes and any truncation marker).
pub(super) const MAX_BYTES: usize = 256 * 1024;

/// The text of one reply, bounded in RAM to at most [`MAX_BYTES`] bytes of its
/// tail. A reply that settled can still miss its commit, so only the next one
/// replaces it.
#[derive(Default)]
pub(super) struct Reply {
    text: VecDeque<u8>,
    truncated: bool,
    /// Some of its text never came, so what did is not what it said.
    lost: bool,
}

impl Reply {
    /// Appends `bytes`, keeping at most [`MAX_BYTES`] UTF-8 bytes of the tail
    /// in memory.
    pub(super) fn push(&mut self, bytes: &[u8]) {
        if self.lost || bytes.is_empty() {
            return;
        }
        if bytes.len() >= MAX_BYTES {
            self.truncated |= !self.text.is_empty() || bytes.len() > MAX_BYTES;
            let mut start = bytes.len() - MAX_BYTES;
            while start < bytes.len() && bytes[start] & 0xC0 == 0x80 {
                start += 1;
            }
            self.text.clear();
            self.text.extend(&bytes[start..]);
            return;
        }
        let excess = self
            .text
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(MAX_BYTES);
        if excess > 0 {
            self.truncated = true;
            self.text.drain(..excess);
            while self.text.front().is_some_and(|byte| byte & 0xC0 == 0x80) {
                self.text.pop_front();
            }
        }
        self.text.extend(bytes);
    }

    pub(super) fn mark_lost(&mut self) {
        self.lost = true;
        self.text.clear();
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// What `turn` ended without, if its last `reply` said anything.
    pub(super) fn unfinished(self, turn: &str, reply: Option<String>) -> Option<UnfinishedReply> {
        if self.lost {
            return None;
        }
        let raw: Vec<u8> = self.text.into();
        let whole = String::from_utf8_lossy(&raw);
        if whole.trim().is_empty() {
            return None;
        }
        // Account for the enclosing JSON quotes (2 bytes), and when truncated,
        // the marker plus escaped newline (`\n` -> 2 bytes in JSON).
        let unquoted = MAX_BYTES.saturating_sub(2);
        let text = if !self.truncated && json_tail(&whole, unquoted).len() == whole.len() {
            whole.into_owned()
        } else {
            let payload = unquoted.saturating_sub(TRANSCRIPT_TRUNCATION_MARKER.len() + 2);
            format!(
                "{TRANSCRIPT_TRUNCATION_MARKER}\n{}",
                json_tail(&whole, payload)
            )
        };
        Some(UnfinishedReply {
            turn: turn.to_owned(),
            reply: reply?,
            text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_stays_bounded_in_ram_and_json_with_truncation_marker() {
        let mut reply = Reply::default();
        let chunk = "🦀".repeat(4096); // 16 KiB per delta
        for _ in 0..64 {
            reply.push(chunk.as_bytes());
            assert!(reply.text.len() <= MAX_BYTES, "len={}", reply.text.len());
        }
        reply.push(b"The end.");
        assert!(reply.text.len() <= MAX_BYTES);
        let unfinished = reply.unfinished("t1", Some("r1".into())).unwrap();
        let encoded = serde_json::to_string(&unfinished.text).unwrap();
        assert!(
            encoded.len() <= MAX_BYTES,
            "encoded JSON {} > MAX_BYTES {MAX_BYTES}",
            encoded.len()
        );
        assert!(unfinished.text.starts_with(TRANSCRIPT_TRUNCATION_MARKER));
        assert!(unfinished.text.ends_with("The end."));
    }
}
