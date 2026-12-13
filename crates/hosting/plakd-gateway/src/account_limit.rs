//! The bound on model relays in flight per gateway account (chapter 02,
//! the gateway's capacity).
//!
//! A relay takes a slot before its upstream request and keeps it until the
//! relay ends. When the account is full, the relay waits in ticket order for
//! at most [`HOLD`], then is refused `busy` and its ticket is remembered for
//! [`TICKET_GRACE`], so asking again with the same operation keeps its place.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use plakous::gateway::protocol::refusal::GatewayRefusal;
use plakous::gateway::protocol::{GatewayAccount, UuidText};
use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;

/// How long one relay waits for a slot before it is refused `busy`. Well
/// under any hop's wait for response headers.
pub(crate) const HOLD: Duration = Duration::from_secs(20);

/// How long a refused waiter's ticket keeps its place.
pub(crate) const TICKET_GRACE: Duration = Duration::from_secs(10);

/// Body bytes one account may hold waiting: an eighth of the relay server's
/// 512 MiB buffer budget, and more than one largest request.
pub(crate) const MAX_WAITING_BYTES: u64 = 64 * 1024 * 1024;

/// Tickets remembered at once; past it a refused ask keeps no place.
const MAX_TICKETS: usize = 4096;

/// Who asked: the account, the caller's quota key and the operation.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct TicketKey {
    pub account: GatewayAccount,
    pub caller: String,
    pub operation: UuidText,
}

pub(crate) struct AccountLimit {
    limit: usize,
    max_waiting: usize,
    draining: AtomicBool,
    drained: Notify,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next_ticket: u64,
    accounts: HashMap<GatewayAccount, Account>,
    /// Refused waiters' places, by who asked: the ticket and its expiry.
    tickets: HashMap<TicketKey, (u64, Instant)>,
}

#[derive(Default)]
struct Account {
    running: usize,
    waiting: BTreeMap<u64, Waiter>,
    waiting_bytes: u64,
}

struct Waiter {
    bytes: u64,
    grant: oneshot::Sender<AccountSlot>,
}

/// One held slot; dropping it hands the slot to the oldest waiter.
pub(crate) struct AccountSlot {
    limit: Arc<AccountLimit>,
    account: Option<GatewayAccount>,
}

impl AccountLimit {
    /// `limit` relays in flight per account and, waiting, at most
    /// `max_waiting` relays and [`MAX_WAITING_BYTES`].
    pub(crate) fn new(limit: u32, max_waiting: u32) -> Self {
        Self {
            limit: usize::try_from(limit).unwrap_or(usize::MAX).max(1),
            max_waiting: usize::try_from(max_waiting).unwrap_or(usize::MAX).max(1),
            draining: AtomicBool::new(false),
            drained: Notify::new(),
            state: Mutex::new(State::default()),
        }
    }

    /// The limit `config` names. Each account may hold waiting as many
    /// relays as it may run, but no more than a quarter of one caller's
    /// in-flight bound, so a saturated account leaves the rest to others.
    pub(crate) fn for_config(config: &crate::server_config::ServerConfig) -> Arc<Self> {
        let max_waiting = config
            .max_inflight_per_account
            .min(config.max_inflight_per_caller / 4);
        Arc::new(Self::new(config.max_inflight_per_account, max_waiting))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Ends every wait with `busy`; later asks are refused at once.
    pub(crate) fn drain(&self) {
        self.draining.store(true, Ordering::Release);
        self.drained.notify_waiters();
    }

    /// A slot for `key.account`, for a relay whose body is `bytes` long.
    /// Waits in ticket order for at most [`HOLD`]. Dropping the future
    /// leaves the queue without a slot.
    pub(crate) async fn acquire(
        self: &Arc<Self>,
        key: TicketKey,
        bytes: u64,
    ) -> Result<AccountSlot, GatewayRefusal> {
        let drained = self.drained.notified();
        tokio::pin!(drained);
        drained.as_mut().enable();
        if self.draining.load(Ordering::Acquire) {
            return Err(busy(1000));
        }
        let now = Instant::now();
        let (ticket, receiver) = {
            let mut state = self.lock();
            state.tickets.retain(|_, (_, expires)| *expires > now);
            let ticket = if let Some((ticket, _)) = state.tickets.remove(&key) {
                ticket
            } else {
                state.next_ticket += 1;
                state.next_ticket
            };
            let account = state.accounts.entry(key.account.clone()).or_default();
            if account.running < self.limit && account.waiting.is_empty() {
                account.running += 1;
                return Ok(self.slot(key.account));
            }
            if account.waiting.len() >= self.max_waiting
                || account.waiting_bytes.saturating_add(bytes) > MAX_WAITING_BYTES
            {
                remember(&mut state, key, ticket, now);
                return Err(busy(0));
            }
            let (grant, receiver) = oneshot::channel();
            account.waiting.insert(ticket, Waiter { bytes, grant });
            account.waiting_bytes = account.waiting_bytes.saturating_add(bytes);
            (ticket, receiver)
        };
        let mut leave = Leave {
            limit: self,
            account: key.account.clone(),
            ticket,
            armed: true,
        };
        tokio::pin!(receiver);
        let hold = tokio::time::sleep(HOLD);
        tokio::select! {
            granted = &mut receiver => {
                leave.armed = false;
                granted.map_err(|_| busy(1000))
            }
            () = hold => {
                leave.armed = false;
                self.refuse_waiter(&mut receiver, key, ticket, false)
            }
            () = &mut drained => {
                leave.armed = false;
                self.refuse_waiter(&mut receiver, key, ticket, true)
            }
        }
    }

    /// Ends one wait without a grant, unless the grant landed first.
    fn refuse_waiter(
        &self,
        receiver: &mut oneshot::Receiver<AccountSlot>,
        key: TicketKey,
        ticket: u64,
        drained: bool,
    ) -> Result<AccountSlot, GatewayRefusal> {
        let mut state = self.lock();
        if !leave_queue(&mut state, &key.account, ticket) {
            // Grants are sent under the lock: a waiter no longer queued
            // holds its slot in the channel.
            return receiver.try_recv().map_err(|_| busy(1000));
        }
        if drained {
            return Err(busy(1000));
        }
        remember(&mut state, key, ticket, Instant::now());
        Err(busy(0))
    }

    fn slot(self: &Arc<Self>, account: GatewayAccount) -> AccountSlot {
        AccountSlot {
            limit: Arc::clone(self),
            account: Some(account),
        }
    }

    fn release(self: &Arc<Self>, account: GatewayAccount) {
        let mut state = self.lock();
        let Some(entry) = state.accounts.get_mut(&account) else {
            return;
        };
        while let Some((_, waiter)) = entry.waiting.pop_first() {
            entry.waiting_bytes = entry.waiting_bytes.saturating_sub(waiter.bytes);
            match waiter.grant.send(self.slot(account.clone())) {
                Ok(()) => return,
                // The waiter left; its slot must not release again here.
                Err(mut slot) => slot.account = None,
            }
        }
        entry.running = entry.running.saturating_sub(1);
        if entry.running == 0 {
            state.accounts.remove(&account);
        }
    }

    #[cfg(test)]
    pub(crate) fn counts(&self, account: &GatewayAccount) -> (usize, usize, usize) {
        let state = self.lock();
        let (running, waiting) = state
            .accounts
            .get(account)
            .map_or((0, 0), |entry| (entry.running, entry.waiting.len()));
        (running, waiting, state.tickets.len())
    }
}

impl Drop for AccountSlot {
    fn drop(&mut self) {
        if let Some(account) = self.account.take() {
            self.limit.release(account);
        }
    }
}

/// Removes a waiter whose future was dropped.
struct Leave<'a> {
    limit: &'a AccountLimit,
    account: GatewayAccount,
    ticket: u64,
    armed: bool,
}

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        if self.armed {
            leave_queue(&mut self.limit.lock(), &self.account, self.ticket);
        }
    }
}

/// Removes `ticket` from `account`'s queue; `false` when it was not queued.
fn leave_queue(state: &mut State, account: &GatewayAccount, ticket: u64) -> bool {
    let Some(entry) = state.accounts.get_mut(account) else {
        return false;
    };
    let Some(waiter) = entry.waiting.remove(&ticket) else {
        return false;
    };
    entry.waiting_bytes = entry.waiting_bytes.saturating_sub(waiter.bytes);
    if entry.running == 0 && entry.waiting.is_empty() {
        state.accounts.remove(account);
    }
    true
}

fn remember(state: &mut State, key: TicketKey, ticket: u64, now: Instant) {
    if state.tickets.len() < MAX_TICKETS {
        state.tickets.insert(key, (ticket, now + TICKET_GRACE));
    }
}

const fn busy(retry_after_ms: u64) -> GatewayRefusal {
    GatewayRefusal::Busy { retry_after_ms }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(account: &str, operation: u8) -> TicketKey {
        TicketKey {
            account: GatewayAccount::new(account).unwrap(),
            caller: "caller".to_owned(),
            operation: UuidText::new(format!("00000000-0000-4000-8000-0000000000{operation:02x}"))
                .unwrap(),
        }
    }

    fn account(name: &str) -> GatewayAccount {
        GatewayAccount::new(name).unwrap()
    }

    /// Lets spawned waiters run without moving the paused clock.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    type Waiting = tokio::task::JoinHandle<Result<AccountSlot, GatewayRefusal>>;

    fn wait(limit: &Arc<AccountLimit>, key: TicketKey) -> Waiting {
        let limit = Arc::clone(limit);
        tokio::spawn(async move { limit.acquire(key, 1).await })
    }

    #[tokio::test(start_paused = true)]
    async fn the_request_past_the_limit_waits_until_one_ends_then_runs_in_order() {
        let limit = Arc::new(AccountLimit::new(2, 8));
        let first = limit.acquire(key("a", 1), 1).await.unwrap();
        let second = limit.acquire(key("a", 2), 1).await.unwrap();
        let third = wait(&limit, key("a", 3));
        settle().await;
        let fourth = wait(&limit, key("a", 4));
        settle().await;
        assert_eq!(limit.counts(&account("a")), (2, 2, 0));
        assert!(!third.is_finished() && !fourth.is_finished());
        drop(first);
        settle().await;
        // The earlier arrival runs; the later one keeps waiting.
        assert!(third.is_finished() && !fourth.is_finished());
        let third = third.await.unwrap().unwrap();
        assert_eq!(limit.counts(&account("a")), (2, 1, 0));
        drop(third);
        let fourth = fourth.await.unwrap().unwrap();
        drop(fourth);
        drop(second);
        assert_eq!(limit.counts(&account("a")), (0, 0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_waiter_takes_no_slot_and_leaves_no_ticket() {
        let limit = Arc::new(AccountLimit::new(1, 8));
        let running = limit.acquire(key("a", 1), 1).await.unwrap();
        let cancelled = wait(&limit, key("a", 2));
        let later = wait(&limit, key("a", 3));
        settle().await;
        cancelled.abort();
        settle().await;
        assert_eq!(limit.counts(&account("a")), (1, 1, 0));
        drop(running);
        // The slot passes over the cancelled waiter to the next one.
        let slot = later.await.unwrap().unwrap();
        assert_eq!(limit.counts(&account("a")), (1, 0, 0));
        drop(slot);
        assert_eq!(limit.counts(&account("a")), (0, 0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn two_accounts_do_not_share_a_count() {
        let limit = Arc::new(AccountLimit::new(1, 8));
        let _full = limit.acquire(key("a", 1), 1).await.unwrap();
        let other = tokio::time::timeout(Duration::from_millis(1), limit.acquire(key("b", 2), 1))
            .await
            .expect("another account waited")
            .unwrap();
        assert_eq!(limit.counts(&account("b")), (1, 0, 0));
        drop(other);
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_held_past_the_hold_is_refused_and_keeps_its_place() {
        let limit = Arc::new(AccountLimit::new(1, 8));
        let running = limit.acquire(key("a", 1), 1).await.unwrap();
        let started = Instant::now();
        let early = wait(&limit, key("a", 2));
        settle().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let late = wait(&limit, key("a", 3));
        settle().await;
        let refused = early.await.unwrap();
        assert!(matches!(
            refused,
            Err(GatewayRefusal::Busy { retry_after_ms: 0 })
        ));
        assert_eq!(started.elapsed(), HOLD);
        assert_eq!(limit.counts(&account("a")), (1, 1, 1));
        // Asking again with the same operation goes ahead of the later one.
        let again = wait(&limit, key("a", 2));
        settle().await;
        assert_eq!(limit.counts(&account("a")), (1, 2, 0));
        drop(running);
        settle().await;
        assert!(again.is_finished() && !late.is_finished());
        drop(again.await.unwrap().unwrap());
        drop(late.await.unwrap().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_ticket_not_claimed_within_its_grace_is_forgotten() {
        let limit = Arc::new(AccountLimit::new(1, 8));
        let running = limit.acquire(key("a", 1), 1).await.unwrap();
        let early = wait(&limit, key("a", 2));
        settle().await;
        let late = wait(&limit, key("a", 3));
        settle().await;
        assert!(early.await.unwrap().is_err());
        tokio::time::sleep(TICKET_GRACE).await;
        // The late waiter's own hold ended too; it re-asks first, in time.
        assert!(late.await.unwrap().is_err());
        let late = wait(&limit, key("a", 3));
        settle().await;
        let early = wait(&limit, key("a", 2));
        settle().await;
        assert_eq!(limit.counts(&account("a")), (1, 2, 0));
        drop(running);
        settle().await;
        assert!(late.is_finished() && !early.is_finished());
        drop(late.await.unwrap().unwrap());
        drop(early.await.unwrap().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn an_ask_past_the_waiting_bound_is_refused_at_once_and_keeps_its_ticket() {
        let limit = Arc::new(AccountLimit::new(1, 2));
        let running = limit.acquire(key("a", 1), 1).await.unwrap();
        let second = wait(&limit, key("a", 2));
        settle().await;
        let third = wait(&limit, key("a", 3));
        settle().await;
        let refused = tokio::time::timeout(Duration::from_millis(1), limit.acquire(key("a", 4), 1))
            .await
            .expect("an ask past the bound waited");
        assert!(matches!(
            refused,
            Err(GatewayRefusal::Busy { retry_after_ms: 0 })
        ));
        assert_eq!(limit.counts(&account("a")), (1, 2, 1));
        // Room frees, a later arrival queues, then the refused ask returns
        // and goes ahead of it.
        drop(running);
        let second = second.await.unwrap().unwrap();
        let later = wait(&limit, key("a", 5));
        settle().await;
        drop(second);
        let third = third.await.unwrap().unwrap();
        let again = wait(&limit, key("a", 4));
        settle().await;
        assert_eq!(limit.counts(&account("a")), (1, 2, 0));
        drop(third);
        settle().await;
        assert!(again.is_finished() && !later.is_finished());
        drop(again.await.unwrap().unwrap());
        drop(later.await.unwrap().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_past_the_waiting_bytes_is_refused_at_once() {
        let limit = Arc::new(AccountLimit::new(1, 8));
        let _running = limit.acquire(key("a", 1), 1).await.unwrap();
        let _waiting = wait(&limit, key("a", 2));
        settle().await;
        assert!(matches!(
            limit.acquire(key("a", 3), MAX_WAITING_BYTES).await,
            Err(GatewayRefusal::Busy { retry_after_ms: 0 })
        ));
        assert_eq!(limit.counts(&account("a")), (1, 1, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn drain_ends_every_wait_with_busy_and_refuses_later_asks() {
        let limit = Arc::new(AccountLimit::new(1, 8));
        let _running = limit.acquire(key("a", 1), 1).await.unwrap();
        let waiting = wait(&limit, key("a", 2));
        settle().await;
        limit.drain();
        assert!(matches!(
            waiting.await.unwrap(),
            Err(GatewayRefusal::Busy {
                retry_after_ms: 1000
            })
        ));
        assert!(matches!(
            limit.acquire(key("b", 3), 1).await,
            Err(GatewayRefusal::Busy {
                retry_after_ms: 1000
            })
        ));
        assert_eq!(limit.counts(&account("a")), (1, 0, 0));
    }
}
