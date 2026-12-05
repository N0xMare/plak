use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use subtle::ConstantTimeEq as _;
use tokio::sync::Notify;
use tokio::time::Instant as Clock;

use super::{
    Bytes, CancellationToken, DeliveryEvent, Duration, Frame, GatewayRefusal, MAX_RELAY_DURATION,
    RelayEnd, RelayEnvelope, UuidText, new_instance,
};
use crate::gateway::protocol::resume::{Cancelled, Reserve, Transmission};

const TRANSMISSION_BYTES: usize = 32 * 1024 * 1024;
const CALLER_BYTES: usize = 64 * 1024 * 1024;
const TOTAL_BYTES: usize = 256 * 1024 * 1024;
const CALLER_RECORDS: usize = 256;
const TOTAL_RECORDS: usize = 1024;
const RECORD_BYTES: usize = 1024;
const FRAME_OWNER_BYTES: usize = 96;
const TERMINAL_BYTES: usize = 512;
const MAX_FRAMES: usize = 64 * 1024;
const RESERVATION_LIFETIME: Duration = Duration::from_secs(30);
pub(super) const PRODUCER_LIFETIME: Duration = Duration::from_secs(20 * 60);
const RETENTION: Duration = Duration::from_secs(5 * 60);

pub(super) type Records = Arc<Mutex<HashMap<UuidText, Arc<Journal>>>>;
pub(super) type Key = Option<[u8; 32]>;
pub(super) type DeliveryAudit = Box<dyn Fn(DeliveryEvent) + Send + Sync>;

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) const fn refused() -> GatewayRefusal {
    GatewayRefusal::ScopeDenied {}
}

pub(super) struct Journal {
    pub(super) scope: Reserve,
    pub(super) cut: CancellationToken,
    pub(super) cancel: CancellationToken,
    pub(super) deadline: Clock,
    caller: String,
    key: Key,
    expires: Clock,
    state: Mutex<State>,
    changed: Notify,
    _cut_guard: Option<Box<dyn std::any::Any + Send + Sync>>,
    audit: DeliveryAudit,
    output: Arc<OutputCharge>,
}

#[derive(Default)]
struct OutputCharge {
    bytes: AtomicUsize,
    released: Notify,
}

struct ChargedFrame {
    bytes: Bytes,
    output: Arc<OutputCharge>,
}

impl AsRef<[u8]> for ChargedFrame {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for ChargedFrame {
    fn drop(&mut self) {
        let charge = self.bytes.len() + FRAME_OWNER_BYTES;
        if self.output.bytes.fetch_sub(charge, Ordering::AcqRel) == charge {
            self.output.released.notify_one();
        }
    }
}

#[derive(Default)]
struct State {
    phase: StatePhase,
    generation: u64,
    frames: Vec<(u64, Bytes)>,
    end: u64,
}

#[derive(Default)]
enum StatePhase {
    #[default]
    Reserved,
    Active,
    Cancelled,
    Ended(Clock),
    Purged,
}

impl Journal {
    pub(super) fn reserve(
        records: &Records,
        instance: &UuidText,
        scope: Reserve,
        caller: String,
        key: Key,
        cut: CancellationToken,
        cut_guard: Option<Box<dyn std::any::Any + Send + Sync>>,
        remaining: Duration,
        audit: DeliveryAudit,
    ) -> Result<Transmission, GatewayRefusal> {
        let mut table = lock(records);
        let (total, caller_bytes, caller_records) =
            table
                .values()
                .fold((0, 0, 0), |(total, bytes, count), entry| {
                    let charge = entry.charge();
                    if entry.caller == caller {
                        (total + charge, bytes + charge, count + 1)
                    } else {
                        (total + charge, bytes, count)
                    }
                });
        if table.len() >= TOTAL_RECORDS
            || caller_records >= CALLER_RECORDS
            || total + TRANSMISSION_BYTES > TOTAL_BYTES
            || caller_bytes + TRANSMISSION_BYTES > CALLER_BYTES
        {
            return Err(GatewayRefusal::Busy {
                retry_after_ms: 500,
            });
        }
        let id = new_instance().ok_or(GatewayRefusal::Internal {})?;
        if table.contains_key(&id) {
            return Err(GatewayRefusal::Internal {});
        }
        let transmission = Transmission {
            instance: instance.clone(),
            id: id.clone(),
        };
        let journal = Arc::new(Self {
            scope,
            cut,
            cancel: CancellationToken::new(),
            deadline: Clock::now() + remaining.min(MAX_RELAY_DURATION),
            caller,
            key,
            expires: Clock::now() + remaining.min(RESERVATION_LIFETIME),
            state: Mutex::default(),
            changed: Notify::new(),
            _cut_guard: cut_guard,
            audit,
            output: Arc::default(),
        });
        table.insert(id.clone(), journal.clone());
        let records = Arc::downgrade(records);
        tokio::spawn(async move {
            if journal.expire().await {
                (journal.audit)(DeliveryEvent::Expire);
            }
            // An HTTP writer may still own a frame when the journal is cut
            // or expires. Keep that allocation charged until it is released.
            while journal.output.bytes.load(Ordering::Acquire) != 0 {
                journal.output.released.notified().await;
            }
            if let Some(records) = records.upgrade() {
                lock(&records).remove(&id);
            }
        });
        Ok(transmission)
    }

    fn charge(&self) -> usize {
        let state = lock(&self.state);
        match state.phase {
            StatePhase::Reserved | StatePhase::Active => TRANSMISSION_BYTES,
            StatePhase::Ended(_) | StatePhase::Cancelled | StatePhase::Purged => {
                RECORD_BYTES
                    + self.output.bytes.load(Ordering::Acquire)
                    + state.frames.capacity() * size_of::<(u64, Bytes)>()
            }
        }
    }

    async fn expire(&self) -> bool {
        let mut timed_out = false;
        loop {
            let changed = self.changed.notified();
            let deadline = match lock(&self.state).phase {
                StatePhase::Active => None,
                StatePhase::Reserved | StatePhase::Cancelled => Some(self.expires),
                StatePhase::Ended(at) => Some(at),
                StatePhase::Purged => break,
            };
            tokio::select! {
                biased;
                () = self.cut.cancelled() => break,
                () = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let mut state = lock(&self.state);
                    // A claim or an End may win against the reservation timer.
                    let expired = match state.phase {
                        StatePhase::Reserved | StatePhase::Cancelled => Clock::now() >= self.expires,
                        StatePhase::Ended(at) => Clock::now() >= at,
                        StatePhase::Active => false,
                        StatePhase::Purged => true,
                    };
                    if expired {
                        timed_out = !matches!(state.phase, StatePhase::Purged);
                        Self::purge(&mut state);
                        break;
                    }
                }
                () = changed => {}
            }
        }
        Self::purge(&mut lock(&self.state));
        self.changed.notify_waiters();
        timed_out
    }

    fn purge(state: &mut State) {
        state.phase = StatePhase::Purged;
        state.frames = Vec::new();
    }

    pub(super) fn authorized(&self, caller: &str, key: Key) -> bool {
        let same_key = match (&self.key, &key) {
            (Some(original), Some(current)) => bool::from(original.ct_eq(current)),
            (None, None) => true,
            _ => false,
        };
        self.caller == caller && same_key && !self.cut.is_cancelled()
    }

    pub(super) fn accepts(&self, envelope: &RelayEnvelope) -> bool {
        self.scope.account == envelope.account
            && self.scope.operation == envelope.operation
            && self.scope.attempt == envelope.attempt
            && self.scope.relay_scope == crate::transport::gateway_wire::relay_scope(envelope)
            && Clock::now() < self.expires
            && !self.cut.is_cancelled()
            && matches!(lock(&self.state).phase, StatePhase::Reserved)
    }

    pub(super) fn reject(&self) {
        let mut state = lock(&self.state);
        if matches!(state.phase, StatePhase::Reserved) {
            Self::purge(&mut state);
            self.changed.notify_waiters();
        }
    }

    pub(super) fn claim(self: &Arc<Self>) -> Result<(Producer, Reader), GatewayRefusal> {
        let mut state = lock(&self.state);
        if Clock::now() >= self.expires
            || self.cut.is_cancelled()
            || !matches!(state.phase, StatePhase::Reserved)
        {
            return Err(refused());
        }
        state.phase = StatePhase::Active;
        self.changed.notify_waiters();
        Ok((Producer(self.clone()), self.reader(&mut state, 0)))
    }

    pub(super) fn cancel(&self) -> Result<Cancelled, GatewayRefusal> {
        let mut state = lock(&self.state);
        if self.cut.is_cancelled() {
            return Err(refused());
        }
        let result = match state.phase {
            StatePhase::Reserved | StatePhase::Cancelled if Clock::now() < self.expires => {
                state.phase = StatePhase::Cancelled;
                self.changed.notify_waiters();
                Ok(Cancelled::NotStarted)
            }
            StatePhase::Active => {
                self.cancel.cancel();
                Ok(Cancelled::Claimed)
            }
            StatePhase::Ended(at) if Clock::now() < at => Ok(Cancelled::Claimed),
            _ => Err(refused()),
        };
        drop(state);
        if result.is_ok() {
            (self.audit)(DeliveryEvent::Cancel);
        }
        result
    }

    pub(super) fn attach(self: &Arc<Self>, cursor: u64) -> Result<Reader, GatewayRefusal> {
        let mut state = lock(&self.state);
        let available = match state.phase {
            StatePhase::Active => true,
            StatePhase::Ended(at) => Clock::now() < at,
            _ => false,
        };
        if !available || self.cut.is_cancelled() || Clock::now() >= self.deadline {
            return Err(refused());
        }
        let index = if cursor == state.end {
            state.frames.len()
        } else {
            state
                .frames
                .binary_search_by_key(&cursor, |(offset, _)| *offset)
                .map_err(|_| refused())?
        };
        let reader = self.reader(&mut state, index);
        drop(state);
        (self.audit)(DeliveryEvent::Reattach);
        Ok(reader)
    }

    fn reader(self: &Arc<Self>, state: &mut State, index: usize) -> Reader {
        state.generation += 1;
        self.changed.notify_waiters();
        Reader {
            journal: self.clone(),
            generation: state.generation,
            index,
        }
    }
}

pub(super) struct Reader {
    journal: Arc<Journal>,
    generation: u64,
    index: usize,
}

impl Reader {
    pub(super) async fn next(&mut self) -> Option<Bytes> {
        loop {
            let changed = self.journal.changed.notified();
            {
                let state = lock(&self.journal.state);
                if state.generation != self.generation
                    || self.journal.cut.is_cancelled()
                    || match state.phase {
                        StatePhase::Purged => true,
                        StatePhase::Ended(at) => Clock::now() >= at,
                        _ => false,
                    }
                {
                    return None;
                }
                if let Some((_, bytes)) = state.frames.get(self.index) {
                    self.index += 1;
                    return Some(bytes.clone());
                }
                if !matches!(state.phase, StatePhase::Active) {
                    return None;
                }
            }
            changed.await;
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let state = lock(&self.journal.state);
        let detached = state.generation == self.generation
            && (matches!(state.phase, StatePhase::Active) || self.index < state.frames.len());
        drop(state);
        if detached {
            (self.journal.audit)(DeliveryEvent::Detach);
        }
    }
}

pub(super) struct Producer(pub(super) Arc<Journal>);

/// A recognized POST that fails before claiming must not leave a usable ticket.
pub(super) struct Claiming(pub(super) Arc<Journal>);

impl Drop for Claiming {
    fn drop(&mut self) {
        self.0.reject();
    }
}

impl Producer {
    pub(super) fn append(&self, mut bytes: Bytes, terminal: bool) -> Result<(), ()> {
        let mut state = lock(&self.0.state);
        if self.0.cut.is_cancelled() || !matches!(state.phase, StatePhase::Active) {
            return Err(());
        }
        if self.0.cancel.is_cancelled() {
            if !terminal {
                return Err(());
            }
            bytes = Bytes::from(
                Frame::End(RelayEnd::Cancelled {})
                    .encode()
                    .map_err(|_| ())?,
            );
        }
        // Charge the worst-case index allocation (Vec grows geometrically)
        // and keep room for End even at the data bound.
        let frame_charge = bytes.len() + FRAME_OWNER_BYTES;
        let charge = RECORD_BYTES
            + self.0.output.bytes.load(Ordering::Relaxed)
            + frame_charge
            + (state.frames.len() + 1).max(4).next_power_of_two() * size_of::<(u64, Bytes)>();
        if !terminal
            && (charge > TRANSMISSION_BYTES - TERMINAL_BYTES
                || state.frames.len() >= MAX_FRAMES - 1)
        {
            return Err(());
        }
        let start = state.end;
        state.end += bytes.len() as u64;
        self.0
            .output
            .bytes
            .fetch_add(frame_charge, Ordering::Relaxed);
        state.frames.push((
            start,
            Bytes::from_owner(ChargedFrame {
                bytes,
                output: self.0.output.clone(),
            }),
        ));
        if terminal {
            state.phase = StatePhase::Ended(Clock::now() + RETENTION);
        }
        self.0.changed.notify_waiters();
        Ok(())
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        if let Ok(bytes) = Frame::End(RelayEnd::GatewayFailed {}).encode() {
            let _ = self.append(Bytes::from(bytes), true);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
