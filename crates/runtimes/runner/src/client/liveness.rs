//! Link liveness and owner renewal have independent schedules.

use std::time::Duration;

use tokio::time::Instant;

use super::{HostFrame, Inner, State, lock};

pub(super) struct Renewal {
    interval: Duration,
    due: Instant,
    awaiting: Option<u64>,
}

impl Renewal {
    pub(super) fn reconnect(&mut self) {
        self.due = Instant::now();
        self.awaiting = None;
    }
}

impl State {
    fn active(&self) -> bool {
        !self.sent.is_empty()
            || self
                .renewal
                .as_ref()
                .is_some_and(|renewal| renewal.awaiting.is_some())
            || self
                .streams
                .values()
                .any(crate::streams::StreamEnds::active)
            || !self.operator_streams.is_empty()
            || !self.reclamation_streams.is_empty()
    }
}

impl Inner {
    pub(super) fn record_work(&self, state: &mut State, id: &str) {
        self.start_work(state);
        state.sent.insert(id.to_owned());
    }

    pub(super) fn start_work(&self, state: &mut State) {
        if !state.active() {
            state.last_heard = Instant::now();
            state.next_ping = state.last_heard + self.windows.ping;
            self.timers_changed.notify_waiters();
        }
    }

    pub(super) fn owner_granted(&self, state: &mut State, lease_ms: u64) {
        if lease_ms != 0 && state.renewal.is_none() {
            let interval = Duration::from_millis(lease_ms) / 3;
            state.renewal = Some(Renewal {
                interval,
                due: Instant::now() + interval,
                awaiting: None,
            });
            self.timers_changed.notify_waiters();
        }
    }

    pub(super) fn renewal_answer(&self, connection: u64, nonce: u64, renewed: bool) {
        let mut state = lock(&self.state);
        if state.connection != connection
            || state.renewal.as_ref().and_then(|renewal| renewal.awaiting) != Some(nonce)
        {
            return;
        }
        if renewed {
            if let Some(renewal) = &mut state.renewal {
                renewal.awaiting = None;
            }
            self.timers_changed.notify_waiters();
        } else {
            // The transport is still usable, but any next owner call needs
            // to prove adoption again.
            state.renewal = None;
            state.lease_generation += 1;
        }
    }

    pub(super) async fn watch_link(&self, connection: u64) {
        let mut nonce = 0_u64;
        loop {
            let changed = self.timers_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (wake, closer) = {
                let mut state = lock(&self.state);
                let Some(sender) = state
                    .sender
                    .clone()
                    .filter(|_| state.connection == connection && !state.closer.is_cancelled())
                else {
                    return;
                };
                let now = Instant::now();
                let mut wake = None;
                if state.active() {
                    let dead = state.last_heard + self.windows.dead;
                    if now >= dead {
                        state.closer.cancel();
                        return;
                    }
                    if now >= state.next_ping {
                        nonce += 1;
                        let _ = sender.send(HostFrame::Ping { nonce });
                        state.next_ping = now + self.windows.ping;
                    }
                    wake = Some(dead.min(state.next_ping));
                }
                let renewal_due = state
                    .renewal
                    .as_ref()
                    .filter(|renewal| renewal.awaiting.is_none())
                    .map(|renewal| renewal.due);
                if renewal_due.is_some_and(|due| now >= due) {
                    self.start_work(&mut state);
                    if let Some(renewal) = &mut state.renewal {
                        nonce += 1;
                        let _ = sender.send(HostFrame::RenewOwnerLease { nonce });
                        renewal.awaiting = Some(nonce);
                        renewal.due = now + renewal.interval;
                    }
                    wake = Some(now);
                } else if let Some(due) = renewal_due {
                    wake = Some(wake.map_or(due, |at| at.min(due)));
                }
                (wake, state.closer.clone())
            };
            tokio::select! {
                () = closer.cancelled() => return,
                () = &mut changed => {},
                () = async {
                    if let Some(at) = wake {
                        tokio::time::sleep_until(at).await;
                    }
                }, if wake.is_some() => {},
            }
        }
    }
}
