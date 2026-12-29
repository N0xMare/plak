//! A paired machine's live readings (chapter 01 §8.4), from its uplink over
//! a channel of their own. The open channel is what keeps them live: the
//! runner takes readings every two seconds until the last one closes.

use futures_util::future::{Either, select};
use plakd_wire_types::machines::{Report, WATCH_MS};
use plakous::runner::protocol::frame::{self, FrameReader};

use super::{LinkError, RunnerHost, Unbound};

/// The start intent of a channel that carries readings, not the runner
/// protocol.
const INTENT_READINGS: u8 = 3;
/// Most bytes one report may take: a full one is well under half.
const REPORT_BYTES: usize = 256 * 1024;

/// Passes each live report to `take` until it answers false, then closes
/// the channel.
///
/// # Errors
/// Returns a runner that is unreachable or full, closed the channel, sent
/// something else, or sent nothing for [`WATCH_MS`]. A runner without
/// readings closes the channel.
pub(in crate::hosted::cloud) async fn watch(
    host: &dyn RunnerHost,
    mut take: impl FnMut(Report) -> bool,
) -> Result<(), LinkError> {
    let unavailable = |error: super::HostError| LinkError::Unavailable(error.to_string());
    let opened = host.open().await.map_err(unavailable)?;
    let channel = Unbound(Some(opened.clone()));
    opened.send(vec![INTENT_READINGS]).map_err(unavailable)?;
    // The runner says no Hello here, so the wait for one ends now.
    opened.send(Vec::new()).map_err(unavailable)?;
    let mut reader = FrameReader::new();
    loop {
        let bytes = match select(opened.recv(), host.sleep(WATCH_MS)).await {
            Either::Left((bytes, _)) => bytes.ok_or(LinkError::Closed)?,
            Either::Right(_) => return Err(LinkError::TimedOut),
        };
        reader.push(&bytes);
        while let Some(body) = reader
            .next_frame()
            .map_err(|_| LinkError::Refused("runner report exceeds its limit"))?
        {
            if body.len() > REPORT_BYTES {
                return Err(LinkError::Refused("runner report exceeds its limit"));
            }
            let report =
                frame::decode(&body).map_err(|_| LinkError::Refused("malformed runner report"))?;
            if !take(report) {
                drop(channel);
                return Ok(());
            }
        }
    }
}
