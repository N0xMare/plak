use std::collections::HashMap;
use std::ops::Deref;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use subtle::ConstantTimeEq as _;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant as Clock;

use super::{
    Bytes, CancellationToken, DeliveryEvent, Duration, Frame, GatewayRefusal, MAX_RELAY_DURATION,
    RelayEnd, RelayEnvelope, UuidText, new_instance,
};
use crate::gateway::protocol::resume::{Cancelled, Reserve, Transmission};

const TRANSMISSION_BYTES: usize = 32 * 1024 * 1024;
const CALLER_BYTES: usize = 64 * 1024 * 1024;
const TOTAL_BYTES: usize = 256 * 1024 * 1024;
const CALLER_RECORDS: usize = 512;
const TOTAL_RECORDS: usize = 1024;
const RECORD_BYTES: usize = 1024;
// Includes the owner and the worst-case amortized growth of the frame index.
const FRAME_OWNER_BYTES: usize = 96 + 2 * size_of::<(u64, Bytes)>();
const TERMINAL_BYTES: usize = 512;
const MAX_FRAMES: usize = 64 * 1024;
const RESERVATION_LIFETIME: Duration = Duration::from_secs(30);
pub(super) const PRODUCER_LIFETIME: Duration = Duration::from_secs(20 * 60);
const RETENTION: Duration = Duration::from_secs(5 * 60);
const DELIVERY_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(super) struct Records(Arc<Table>);

pub(super) struct Table {
    journals: Mutex<HashMap<UuidText, Arc<Journal>>>,
    quota: Arc<Semaphore>,
}

impl Default for Records {
    fn default() -> Self {
        Self(Arc::new(Table {
            journals: Mutex::default(),
            quota: Arc::new(Semaphore::new(TOTAL_BYTES)),
        }))
    }
}

impl Deref for Records {
    type Target = Mutex<HashMap<UuidText, Arc<Journal>>>;

    fn deref(&self) -> &Self::Target {
        &self.0.journals
    }
}

struct Charge {
    _total: OwnedSemaphorePermit,
    _caller: OwnedSemaphorePermit,
}

impl Charge {
    fn acquire(total: &Arc<Semaphore>, caller: &Arc<Semaphore>, bytes: usize) -> Option<Self> {
        let bytes = u32::try_from(bytes).ok()?;
        Some(Self {
            _total: total.clone().try_acquire_many_owned(bytes).ok()?,
            _caller: caller.clone().try_acquire_many_owned(bytes).ok()?,
        })
    }
}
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
    total_quota: Arc<Semaphore>,
    caller_quota: Arc<Semaphore>,
    _record: Charge,
}

#[derive(Default)]
struct OutputCharge {
    bytes: AtomicUsize,
    released: Notify,
}

struct ChargedFrame {
    bytes: Bytes,
    _charge: Charge,
    // Drop last: the journal's reaper can discard the caller's quota once
    // this counter reaches zero.
    _usage: FrameUsage,
}

struct FrameUsage {
    output: Arc<OutputCharge>,
    bytes: usize,
}

impl AsRef<[u8]> for ChargedFrame {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for FrameUsage {
    fn drop(&mut self) {
        if self.output.bytes.fetch_sub(self.bytes, Ordering::AcqRel) == self.bytes {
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
    terminal: Option<Charge>,
    release_at: Option<Clock>,
}

#[derive(Default)]
enum StatePhase {
    #[default]
    Reserved,
    Active,
    Cancelled,
    Ended(Clock),
    Delivered(Clock),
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
        let busy = || GatewayRefusal::Busy {
            retry_after_ms: 500,
        };
        let mut same_caller = table.values().filter(|entry| entry.caller == caller);
        let first = same_caller.next();
        if table.len() >= TOTAL_RECORDS
            || same_caller.count() + usize::from(first.is_some()) >= CALLER_RECORDS
        {
            return Err(busy());
        }
        let caller_quota = first.map_or_else(
            || Arc::new(Semaphore::new(CALLER_BYTES)),
            |journal| journal.caller_quota.clone(),
        );
        let total_quota = records.0.quota.clone();
        let record = Charge::acquire(&total_quota, &caller_quota, RECORD_BYTES).ok_or_else(busy)?;
        let terminal =
            Charge::acquire(&total_quota, &caller_quota, TERMINAL_BYTES).ok_or_else(busy)?;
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
            state: Mutex::new(State {
                terminal: Some(terminal),
                ..State::default()
            }),
            changed: Notify::new(),
            _cut_guard: cut_guard,
            audit,
            output: Arc::default(),
            total_quota,
            caller_quota,
            _record: record,
        });
        table.insert(id.clone(), journal.clone());
        let records = Arc::downgrade(&records.0);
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
                lock(&records.journals).remove(&id);
            }
        });
        Ok(transmission)
    }

    async fn expire(&self) -> bool {
        let mut timed_out = false;
        loop {
            let changed = self.changed.notified();
            let deadline = {
                let state = lock(&self.state);
                match state.phase {
                    StatePhase::Active => None,
                    StatePhase::Reserved | StatePhase::Cancelled => Some(self.expires),
                    StatePhase::Ended(at) => Some(state.release_at.unwrap_or(at)),
                    StatePhase::Delivered(at) => Some(at),
                    StatePhase::Purged => break,
                }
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
                        StatePhase::Ended(at) | StatePhase::Delivered(at) => Clock::now() >= at,
                        StatePhase::Active => false,
                        StatePhase::Purged => true,
                    };
                    if expired {
                        timed_out = !matches!(state.phase, StatePhase::Purged);
                        Self::purge(&mut state);
                        break;
                    }
                    if let StatePhase::Ended(at) = state.phase
                        && state.release_at.is_some_and(|release| Clock::now() >= release)
                    {
                        Self::release_frames(&mut state, at);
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
        state.terminal = None;
    }

    fn release_frames(state: &mut State, expires: Clock) {
        state.frames = Vec::new();
        state.release_at = None;
        state.phase = StatePhase::Delivered(expires);
    }

    pub(super) fn authorized(&self, caller: &str, key: Key) -> bool {
        let same_key = match (&self.key, &key) {
            (Some(original), Some(current)) => bool::from(original.ct_eq(current)),
            (None, None) => true,
            _ => false,
        };
        self.caller == caller && same_key && !self.cut.is_cancelled()
    }

    pub(super) fn validate(&self, envelope: &RelayEnvelope) -> Result<(), GatewayRefusal> {
        if self.scope.account == envelope.account
            && self.scope.operation == envelope.operation
            && self.scope.attempt == envelope.attempt
            && self.scope.relay_scope == crate::transport::gateway_wire::relay_scope(envelope)
        {
            self.check_reserved()
        } else {
            Err(refused())
        }
    }

    pub(super) fn check_reserved(&self) -> Result<(), GatewayRefusal> {
        self.check_claim(&lock(&self.state))
    }

    fn check_claim(&self, state: &State) -> Result<(), GatewayRefusal> {
        if self.cut.is_cancelled() {
            return Err(refused());
        }
        match state.phase {
            StatePhase::Reserved if Clock::now() < self.expires => Ok(()),
            StatePhase::Active | StatePhase::Ended(_) | StatePhase::Delivered(_) => {
                Err(GatewayRefusal::AlreadyClaimed {})
            }
            _ => Err(refused()),
        }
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
        self.check_claim(&state)?;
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
                state.terminal = None;
                self.changed.notify_waiters();
                Ok(Cancelled::NotStarted)
            }
            StatePhase::Active => {
                self.cancel.cancel();
                Ok(Cancelled::Claimed)
            }
            StatePhase::Ended(at) | StatePhase::Delivered(at) if Clock::now() < at => {
                Ok(Cancelled::Claimed)
            }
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
            StatePhase::Ended(at) | StatePhase::Delivered(at) => Clock::now() < at,
            _ => false,
        };
        if !available || self.cut.is_cancelled() || Clock::now() >= self.deadline {
            return Err(refused());
        }
        let index = if cursor == state.end {
            if let StatePhase::Ended(at) = state.phase {
                Self::release_frames(&mut state, at);
            }
            state.frames.len()
        } else {
            state
                .frames
                .binary_search_by_key(&cursor, |(offset, _)| *offset)
                .map_err(|_| refused())?
        };
        state.release_at = None;
        let reader = self.reader(&mut state, index);
        drop(state);
        (self.audit)(DeliveryEvent::Reattach);
        Ok(reader)
    }

    pub(super) async fn wait_claim(&self, cursor: u64) -> Result<(), GatewayRefusal> {
        loop {
            let changed = self.changed.notified();
            if !matches!(lock(&self.state).phase, StatePhase::Reserved) {
                return Ok(());
            }
            if cursor != 0 || Clock::now() >= self.expires {
                return Err(refused());
            }
            tokio::select! {
                biased;
                () = self.cut.cancelled() => return Err(refused()),
                () = tokio::time::sleep_until(self.expires) => return Err(refused()),
                () = changed => {}
            }
        }
    }

    pub(super) async fn finished(&self) {
        loop {
            let changed = self.changed.notified();
            if !matches!(lock(&self.state).phase, StatePhase::Active) {
                return;
            }
            changed.await;
        }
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
    pub(super) journal: Arc<Journal>,
    generation: u64,
    index: usize,
}

impl Reader {
    pub(super) async fn next(&mut self) -> Option<Bytes> {
        loop {
            let changed = self.journal.changed.notified();
            {
                let mut state = lock(&self.journal.state);
                if state.generation != self.generation
                    || self.journal.cut.is_cancelled()
                    || match state.phase {
                        StatePhase::Purged => true,
                        StatePhase::Ended(at) | StatePhase::Delivered(at) => Clock::now() >= at,
                        _ => false,
                    }
                {
                    return None;
                }
                if let Some((_, bytes)) = state.frames.get(self.index) {
                    let bytes = bytes.clone();
                    self.index += 1;
                    return Some(bytes);
                }
                if let StatePhase::Ended(at) = state.phase
                    && state.release_at.is_none()
                {
                    // Pulling End into the HTTP writer is not delivery proof.
                    state.release_at = Some((Clock::now() + DELIVERY_GRACE).min(at));
                    self.journal.changed.notify_waiters();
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
        let frame_charge = bytes.len() + FRAME_OWNER_BYTES;
        let charge = if terminal {
            state
                .terminal
                .take()
                .filter(|_| frame_charge <= TERMINAL_BYTES)
        } else if RECORD_BYTES
            + self.0.output.bytes.load(Ordering::Relaxed)
            + frame_charge
            + TERMINAL_BYTES
            <= TRANSMISSION_BYTES
            && state.frames.len() < MAX_FRAMES - 1
        {
            Charge::acquire(&self.0.total_quota, &self.0.caller_quota, frame_charge)
        } else {
            None
        }
        .ok_or(())?;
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
                _charge: charge,
                _usage: FrameUsage {
                    output: self.0.output.clone(),
                    bytes: frame_charge,
                },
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
