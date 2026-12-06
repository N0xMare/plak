//! A hosted object's leg on the runner-link relay, without I/O. The relay
//! forwards bounded chunks and returns one credit per chunk the peer read;
//! this leg never has more than the relay window in flight and fails the
//! channel, rather than buffering without bound, when its own queue fills.

use std::collections::VecDeque;
use std::fmt;

/// Largest chunk the relay forwards.
pub const CHUNK: usize = 32 * 1024;
/// Chunks in flight before the relay returns credit.
pub const WINDOW: usize = 8;
/// The relay's receipt prefix on each delivered chunk.
const RECEIPT: usize = 36;
/// Unsent bytes this leg queues before it fails the channel.
pub const QUEUE_BYTES: usize = 512 * 1024;
const READY: &str = "edge-ready-v1";
const IDLE: &str = "edge-idle-v1";
const CREDIT: &str = "edge-credit-v1";
const READ: &str = "edge-read-v1:";

/// Why the leg failed. The channel closes and nothing is replayed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LegError {
    /// The relay broke the leg protocol.
    Protocol(&'static str),
    /// The peer did not drain the window and the bounded queue filled.
    Backpressure,
}

impl fmt::Display for LegError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(reason) => write!(f, "relay leg protocol: {reason}"),
            Self::Backpressure => f.write_str("relay leg backpressure exceeded its bound"),
        }
    }
}

impl std::error::Error for LegError {}

/// One WebSocket message to send.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Message {
    /// A text control message.
    Text(String),
    /// A binary chunk.
    Binary(Vec<u8>),
}

/// The leg's state.
#[derive(Debug, Default)]
pub struct Leg {
    ready: bool,
    outstanding: usize,
    queue: VecDeque<Vec<u8>>,
    queued: usize,
    controls: Vec<String>,
}

impl Leg {
    /// Whether both legs are paired.
    #[must_use]
    pub const fn ready(&self) -> bool {
        self.ready
    }

    /// Handles a text message from the relay.
    ///
    /// # Errors
    /// Refuses an unknown message or a credit nothing earned.
    pub fn receive_text(&mut self, text: &str) -> Result<(), LegError> {
        match text {
            READY if !self.ready => self.ready = true,
            CREDIT if self.outstanding > 0 => self.outstanding -= 1,
            IDLE => {}
            _ => return Err(LegError::Protocol("unexpected relay message")),
        }
        Ok(())
    }

    /// Handles a delivered chunk and returns its payload. Its read receipt
    /// is queued at once: the payload is consumed when this returns.
    ///
    /// # Errors
    /// Refuses a chunk before pairing or without a receipt.
    pub fn receive_binary(&mut self, bytes: &[u8]) -> Result<Vec<u8>, LegError> {
        if !self.ready {
            return Err(LegError::Protocol("relay chunk before pairing"));
        }
        if bytes.len() <= RECEIPT || bytes.len() > RECEIPT + CHUNK {
            return Err(LegError::Protocol("relay chunk outside its bounds"));
        }
        let (receipt, payload) = bytes.split_at(RECEIPT);
        let receipt = std::str::from_utf8(receipt)
            .ok()
            .filter(|receipt| {
                receipt
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
            })
            .ok_or(LegError::Protocol("invalid relay receipt"))?;
        self.controls.push(format!("{READ}{receipt}"));
        Ok(payload.to_vec())
    }

    /// Queues bytes toward the peer in relay-sized chunks.
    ///
    /// # Errors
    /// Fails the channel when the bounded queue would overflow.
    pub fn send(&mut self, bytes: &[u8]) -> Result<(), LegError> {
        if self.queued + bytes.len() > QUEUE_BYTES {
            return Err(LegError::Backpressure);
        }
        for chunk in bytes.chunks(CHUNK) {
            self.queue.push_back(chunk.to_vec());
        }
        self.queued += bytes.len();
        Ok(())
    }

    /// Messages to send now: receipts first, then chunks the window admits.
    pub fn drain(&mut self) -> Vec<Message> {
        let mut messages: Vec<_> = self.controls.drain(..).map(Message::Text).collect();
        while self.ready && self.outstanding < WINDOW {
            let Some(chunk) = self.queue.pop_front() else {
                break;
            };
            self.queued -= chunk.len();
            self.outstanding += 1;
            messages.push(Message::Binary(chunk));
        }
        messages
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{CHUNK, Leg, LegError, Message, QUEUE_BYTES, WINDOW};

    const RECEIPT: &str = "00000000-0000-4000-8000-000000000001";

    #[test]
    fn chunks_wait_for_pairing_and_credit() {
        let mut leg = Leg::default();
        leg.send(&vec![1; CHUNK * (WINDOW + 2)]).unwrap_or_default();
        assert_eq!(leg.drain(), Vec::new());
        assert!(leg.receive_binary(b"early").is_err());
        assert_eq!(leg.receive_text("edge-ready-v1"), Ok(()));
        assert_eq!(leg.drain().len(), WINDOW);
        assert_eq!(leg.drain(), Vec::new());
        assert_eq!(leg.receive_text("edge-credit-v1"), Ok(()));
        assert_eq!(leg.drain().len(), 1);
    }

    #[test]
    fn delivered_chunks_are_receipted() {
        let mut leg = Leg::default();
        assert_eq!(leg.receive_text("edge-ready-v1"), Ok(()));
        let chunk = [RECEIPT.as_bytes(), b"payload"].concat();
        assert_eq!(leg.receive_binary(&chunk), Ok(b"payload".to_vec()));
        assert_eq!(
            leg.drain(),
            vec![Message::Text(format!("edge-read-v1:{RECEIPT}"))]
        );
        assert!(
            leg.receive_binary(&[b"not a receipt at all, not at all...".as_slice(), b"x"].concat())
                .is_err()
        );
    }

    #[test]
    fn unearned_credit_and_overflow_fail_the_leg() {
        let mut leg = Leg::default();
        assert!(leg.receive_text("edge-credit-v1").is_err());
        assert!(leg.receive_text("something-else").is_err());
        assert_eq!(leg.send(&vec![0; QUEUE_BYTES]), Ok(()));
        assert_eq!(leg.send(&[0]), Err(LegError::Backpressure));
    }
}
