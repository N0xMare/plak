//! Fail-fast pool-wide accounting for retained wire buffers.

use std::ops::Deref;
use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::protocol::{Error, MAX_REQUEST};

#[derive(Clone)]
pub(super) struct Budget {
    bytes: Arc<Semaphore>,
    drains: Arc<Semaphore>,
}

impl Default for Budget {
    fn default() -> Self {
        Self::with_capacity(2 * super::http::MAX_RESPONSE_BODY_BYTES)
    }
}

impl Budget {
    pub(super) fn with_capacity(bytes: usize) -> Self {
        Self {
            bytes: Arc::new(Semaphore::new(bytes)),
            drains: Arc::new(Semaphore::new(super::pool::MAX_IN_FLIGHT_CALLS)),
        }
    }

    pub(super) fn reserve(&self, bytes: usize) -> Result<OwnedSemaphorePermit, Error> {
        let count = u32::try_from(bytes).map_err(|_| Error::Limit)?;
        self.bytes
            .clone()
            .try_acquire_many_owned(count)
            .map_err(|_| Error::Limit)
    }

    pub(super) fn drain_terminal(&self, body: plakous_providers::transport::ResponseBody) {
        if let Ok(permit) = self.drains.clone().try_acquire_owned() {
            tokio::spawn(async move {
                let _permit = permit;
                let _ = body.close_after_protocol_terminal().await;
            });
        }
    }

    pub(super) fn frame(&self) -> Frame {
        Frame {
            budget: self.clone(),
            bytes: Vec::new(),
            reserved: None,
        }
    }

    pub(super) fn encode(&self, message: &impl serde::Serialize) -> Result<Frame, Error> {
        let mut frame = self.frame();
        serde_json::to_writer(&mut frame, message).map_err(|_| Error::NotSent)?;
        Ok(frame)
    }
}

pub(super) struct Frame {
    budget: Budget,
    bytes: Vec<u8>,
    reserved: Option<OwnedSemaphorePermit>,
}

impl Frame {
    pub(super) fn extend(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let need = self
            .bytes
            .len()
            .checked_add(bytes.len())
            .ok_or(Error::Limit)?;
        if need > self.bytes.capacity() {
            let capacity = self.bytes.capacity();
            let proposed = capacity
                .saturating_mul(2)
                .clamp(256, super::http::MAX_RESPONSE_BODY_BYTES)
                .max(need);
            let (target, reserve) = match self.budget.reserve(proposed - capacity) {
                Ok(reserve) => (proposed, reserve),
                Err(_) => (need, self.budget.reserve(need - capacity)?),
            };
            if let Some(held) = &mut self.reserved {
                held.merge(reserve);
            } else {
                self.reserved = Some(reserve);
            }
            self.bytes.reserve_exact(target - self.bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    /// Charge both live allocations, but reclaim frame slack before letting
    /// its growth policy prevent a decode.
    pub(super) fn reserve_decode(&mut self) -> Result<OwnedSemaphorePermit, Error> {
        if let Ok(permit) = self.budget.reserve(self.bytes.len()) {
            return Ok(permit);
        }
        if let Some(held) = &mut self.reserved {
            self.bytes.shrink_to_fit();
            drop(held.split(held.num_permits().saturating_sub(self.bytes.capacity())));
        }
        self.budget.reserve(self.bytes.len())
    }

    pub(super) fn without_bom(mut self) -> Self {
        if self.bytes.starts_with(b"\xef\xbb\xbf") {
            drop(self.bytes.drain(..3));
        }
        self
    }

    pub(super) fn into_http(
        self,
    ) -> (
        plakous_providers::transport::Bytes,
        Option<OwnedSemaphorePermit>,
    ) {
        (self.bytes.into(), self.reserved)
    }
}

impl Deref for Frame {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl std::io::Write for Frame {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.len().saturating_add(bytes.len()) > MAX_REQUEST {
            return Err(std::io::Error::other("mcp request exceeds its wire limit"));
        }
        self.extend(bytes).map_err(std::io::Error::other)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unused_frame_capacity_does_not_prevent_decoding() -> Result<(), Error> {
        let budget = Budget::with_capacity(620);
        let mut frame = budget.frame();
        frame.extend(&[0; 200])?;
        frame.extend(&[0; 100])?;
        let decoded = frame.reserve_decode()?;
        assert_eq!(frame.len(), 300);
        assert!(budget.reserve(21).is_err());
        drop(frame);
        let room = budget.reserve(320)?;
        assert!(budget.reserve(1).is_err());
        drop((decoded, room));
        assert!(budget.reserve(620).is_ok());
        Ok(())
    }
}
