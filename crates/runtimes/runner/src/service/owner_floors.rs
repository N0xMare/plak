//! A normal bound host may read a bounded set of its own floors, without adopting them.
use super::{Refusal, RunnerFrame, RunnerService, lock, refused};

impl RunnerService {
    pub(super) fn owner_floors(
        &self,
        host: &str,
        request_id: String,
        lines: &[String],
    ) -> RunnerFrame {
        if !valid_floor_query(lines) {
            return refused(Some(request_id), Refusal::Malformed {
                detail: "owner-floor reads require 1..=256 unique line IDs of at most 128 printable ASCII bytes".into(),
            });
        }
        match lock(&self.inner.tables).read_owner_floors(host, lines) {
            Ok(floors) => RunnerFrame::OwnerFloors { request_id, floors },
            Err(_) => refused(Some(request_id), Refusal::Unsupported {
                what: "durable owner floors cannot be reloaded; keep the build that wrote them and repair the records without discarding fences".into(),
            }),
        }
    }
}

fn valid_floor_query(lines: &[String]) -> bool {
    !lines.is_empty()
        && lines.len() <= crate::protocol::OWNER_FLOOR_QUERY_LIMIT
        && lines.iter().all(|line| {
            !line.is_empty()
                && line.len() <= 128
                && line.bytes().all(|byte| byte.is_ascii_graphic())
        })
        && lines
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            == lines.len()
}
