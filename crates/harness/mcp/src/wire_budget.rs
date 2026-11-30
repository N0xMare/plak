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
        Self {
            bytes: Arc::new(Semaphore::new(128 * 1024 * 1024)),
            drains: Arc::new(Semaphore::new(super::pool::MAX_IN_FLIGHT_CALLS)),
        }
    }
}

impl Budget {
    pub(super) fn reserve(&self, bytes: usize) -> Result<OwnedSemaphorePermit, Error> {
        let count = u32::try_from(bytes).map_err(|_| Error::Limit)?;
        self.bytes
            .clone()
            .try_acquire_many_owned(count)
            .map_err(|_| Error::Limit)
    }

    pub(super) fn drain_terminal(&self, body: plakous_http::ResponseBody) {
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
            let target = need.max(self.bytes.capacity().saturating_mul(2)).max(256);
            let reserve = self.budget.reserve(target - self.bytes.capacity())?;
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

    pub(super) fn into_http(self) -> (plakous_http::Bytes, Option<OwnedSemaphorePermit>) {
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
