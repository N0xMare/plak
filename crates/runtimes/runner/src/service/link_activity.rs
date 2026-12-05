//! Calls on this connection, not work retained for a future connection.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{HostFrame, RunnerFrame, lock};

#[derive(Default)]
pub(super) struct Calls {
    pub(super) closer: super::CancellationToken,
    handshake: AtomicBool,
    requests: Mutex<HashSet<String>>,
    transfers: Mutex<HashSet<String>>,
    renewals: Mutex<HashSet<u64>>,
}

impl Calls {
    pub(super) fn active(&self) -> bool {
        self.handshake.load(Ordering::Acquire)
            || !lock(&self.requests).is_empty()
            || !lock(&self.transfers).is_empty()
            || !lock(&self.renewals).is_empty()
    }

    pub(super) fn begin_handshake(&self) {
        self.handshake.store(true, Ordering::Release);
    }

    pub(super) fn end_handshake(&self) {
        self.handshake.store(false, Ordering::Release);
    }

    pub(super) fn forget_request(&self, id: &str) {
        lock(&self.requests).remove(id);
    }

    pub(super) fn received(&self, frame: &HostFrame) {
        let id = match frame {
            HostFrame::Request(request) => &request.request_id,
            HostFrame::Lines { request_id }
            | HostFrame::CarryLines { request_id }
            | HostFrame::OwnerFloors { request_id, .. }
            | HostFrame::JobTerminals { request_id, .. }
            | HostFrame::ForgetOwnerWitnesses { request_id, .. } => request_id,
            HostFrame::TransferOwner(transfer) => {
                lock(&self.transfers).insert(transfer.control_id.clone());
                return;
            }
            HostFrame::RenewOwnerLease { nonce } => {
                lock(&self.renewals).insert(*nonce);
                return;
            }
            _ => return,
        };
        lock(&self.requests).insert(id.clone());
    }

    pub(super) fn answered(&self, frame: &RunnerFrame) {
        let id = match frame {
            RunnerFrame::Result { request_id, .. }
            | RunnerFrame::Error { request_id, .. }
            | RunnerFrame::NotSeen { request_id, .. }
            | RunnerFrame::StaleRequest { request_id, .. }
            | RunnerFrame::Spent { request_id, .. }
            | RunnerFrame::Expired { request_id, .. }
            | RunnerFrame::Lines { request_id, .. }
            | RunnerFrame::OwnerFloors { request_id, .. }
            | RunnerFrame::JobTerminals { request_id, .. }
            | RunnerFrame::OwnerWitnessesForgotten { request_id, .. }
            | RunnerFrame::Refused {
                request_id: Some(request_id),
                ..
            }
            | RunnerFrame::StaleOwner {
                request_id: Some(request_id),
                ..
            } => request_id,
            RunnerFrame::TransferAccepted { control_id, .. }
            | RunnerFrame::TransferRefused { control_id, .. }
            | RunnerFrame::StaleOwner {
                control_id: Some(control_id),
                ..
            } => {
                lock(&self.transfers).remove(control_id);
                return;
            }
            RunnerFrame::OwnerLeaseRenewed { nonce, .. } => {
                lock(&self.renewals).remove(nonce);
                return;
            }
            _ => return,
        };
        self.forget_request(id);
    }
}
