//! Calls on this connection, not work retained for a future connection.

use std::collections::HashSet;
use std::sync::Mutex;

use super::{HostFrame, RunnerFrame, lock};

#[derive(Default)]
pub(super) struct Calls(Mutex<(HashSet<String>, HashSet<String>)>);

impl Calls {
    pub(super) fn active(&self) -> bool {
        let calls = lock(&self.0);
        !calls.0.is_empty() || !calls.1.is_empty()
    }

    pub(super) fn forget_request(&self, id: &str) {
        lock(&self.0).0.remove(id);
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
                lock(&self.0).1.insert(transfer.control_id.clone());
                return;
            }
            _ => return,
        };
        lock(&self.0).0.insert(id.clone());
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
                lock(&self.0).1.remove(control_id);
                return;
            }
            _ => return,
        };
        self.forget_request(id);
    }
}
