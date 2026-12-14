//! The short-lived account facts cache of one gateway client over a bound
//! HTTP carrier (spec 01 §7.5).
//!
//! Only a gateway custodian reads and fills it, so local custody, test
//! custodians, direct file auth and native socket carriers never see it. An entry is kept only for
//! Ready facts with current consent whose access token is far from expiry,
//! answers reads for at most [`FACTS_TTL`], and is dropped as soon as the
//! gateway answers anything else for its account: refused facts or refresh,
//! a relay refusal such as `fence_moved`, or an upstream 401.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use crate::gateway::protocol::facts::{AccountFacts, Consent, CredentialStatus};
use crate::transport::control::Instant;

/// How long one entry answers facts reads: one session setup or tool round.
pub const FACTS_TTL: Duration = Duration::from_secs(10);

/// How far from expiry an access token must be for its facts to be kept:
/// past every provider's refresh lead (at most five minutes) and the TTL.
pub const FACTS_EXPIRY_MARGIN: Duration = Duration::from_secs(10 * 60);

/// The most accounts one client keeps facts for.
const MAX_ENTRIES: usize = 64;

struct Entry {
    facts: AccountFacts,
    until: Instant,
}

/// Facts kept per gateway account for one client and every custodian
/// sharing it.
#[derive(Default)]
pub(crate) struct FactsCache(Mutex<BTreeMap<String, Entry>>);

#[cfg_attr(
    not(feature = "auth-gateway"),
    allow(dead_code, reason = "only a gateway custodian reads and fills it")
)]
impl FactsCache {
    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Entry>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The kept facts of `account`, while they are younger than the TTL at
    /// `now` and still outside the expiry margin.
    pub(crate) fn get(&self, account: &str, now: Instant) -> Option<AccountFacts> {
        let mut entries = self.entries();
        let entry = entries.get(account)?;
        if now < entry.until && cacheable(&entry.facts, wall_unix_ms()) {
            return Some(entry.facts.clone());
        }
        entries.remove(account);
        None
    }

    /// Keeps `facts` from `now` when they may be cached, and otherwise drops
    /// whatever was kept for their account.
    pub(crate) fn put(&self, facts: &AccountFacts, now: Instant) {
        let account = facts.account.as_str();
        let mut entries = self.entries();
        if !cacheable(facts, wall_unix_ms()) {
            entries.remove(account);
            return;
        }
        if !entries.contains_key(account) && entries.len() >= MAX_ENTRIES {
            entries.retain(|_, entry| now < entry.until);
            if entries.len() >= MAX_ENTRIES
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.until)
                    .map(|(account, _)| account.clone())
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(
            account.to_owned(),
            Entry {
                facts: facts.clone(),
                until: now + FACTS_TTL,
            },
        );
    }

    /// Drops the kept facts of `account`.
    pub(crate) fn invalidate(&self, account: &str) {
        self.entries().remove(account);
    }
}

/// Whether `facts` may answer a later read: Ready with a fence, current
/// consent where a profile applies, and an access token that expires after
/// the margin from the wall clock `now_ms`.
fn cacheable(facts: &AccountFacts, now_ms: Option<u64>) -> bool {
    let margin = u64::try_from(FACTS_EXPIRY_MARGIN.as_millis()).unwrap_or(u64::MAX);
    facts.credential.status == CredentialStatus::Ready
        && facts.credential.generation.is_some()
        && facts.identity.is_some()
        && facts
            .profile
            .as_ref()
            .is_none_or(|profile| profile.consent == Consent::Current)
        && facts
            .credential
            .access_expires_at_unix_ms
            .zip(now_ms)
            .is_some_and(|(expires, now)| expires > now.saturating_add(margin))
}

#[cfg(not(target_arch = "wasm32"))]
fn wall_unix_ms() -> Option<u64> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    u64::try_from(elapsed.as_millis()).ok()
}

#[cfg(target_arch = "wasm32")]
fn wall_unix_ms() -> Option<u64> {
    let now = plakous_model::local_runtime::wall_now()?;
    now.seconds()
        .checked_mul(1000)?
        .checked_add(u64::from(now.nanoseconds() / 1_000_000))
}
