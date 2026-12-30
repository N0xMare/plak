//! Signing in to a provider account from an app (chapter 02 §4.7), and
//! telling every connected device of it.
//!
//! A device login finishes at the gateway by itself, also when the app that
//! started it is gone. So Home watches the account of each one it opened, and
//! asks the gateway until it was told of the end. When it is told of none, as
//! after its permission for the account was taken away, the devices hear that
//! the account may have been signed in.

use std::collections::HashSet;

use plakd_wire_types::sign_in::{
    AttemptRequest, CompleteRequest, OfferRequest, Progress, Refusal, Refused, StartRequest, State,
};
use plakous::gateway::protocol::admin::LoginPhase;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{HomeActor, HomePlatform, HomeResponse, IngressIdentity, Result};
use crate::hosted::cloud::gateway::sign_in::{self, SignIns, WATCH_MS};
use crate::hosted::cloud::{LocalTimerKind, Timer};

/// How often Home asks for the logins it watches.
const EVERY_MS: i64 = 10_000;

impl<P: HomePlatform> HomeActor<P> {
    /// One of the sign-in routes: its last segment and body.
    pub(super) async fn sign_in(
        &self,
        identity: &IngressIdentity,
        step: &str,
        body: Option<&str>,
    ) -> Result<HomeResponse> {
        let Some((transport, key)) = self.host().gateway_transport() else {
            return reply::<()>(Err(sign_in::refused(Refusal::GatewayUnavailable)));
        };
        let sign_ins = SignIns::new(transport, key, &identity.principal);
        // Whoever reads this body must not repeat it: it may hold a code.
        let invalid = || Ok(HomeResponse::empty(400));
        let body = body.unwrap_or_default();
        let now = self.now();
        let (attempt, pasted) = match step {
            "offer" => {
                let Some(OfferRequest { account }) = read(body) else {
                    return invalid();
                };
                return reply(sign_ins.offer(&account).await);
            }
            "start" => {
                let Some(request) = read::<StartRequest>(body) else {
                    return invalid();
                };
                let opened = sign_ins
                    .start(&request.account, &request.notice_revision, now)
                    .await;
                if opened.is_ok() {
                    let now = self.now();
                    let until = now.saturating_add(WATCH_MS);
                    let watch = format!("{until} {}", request.account);
                    self.run(|tx| {
                        let protocol = tx.protocol();
                        protocol.set_timer(LocalTimerKind::SignInWatch, &watch, now + EVERY_MS)
                    })?;
                    self.publish_alarm().await?;
                }
                return reply(opened);
            }
            "complete" => {
                let Some(request) = read::<CompleteRequest>(body) else {
                    return invalid();
                };
                (request.attempt, Some(request.pasted))
            }
            "poll" | "cancel" => {
                let Some(AttemptRequest { attempt }) = read(body) else {
                    return invalid();
                };
                (attempt, None)
            }
            _ => return Ok(HomeResponse::empty(404)),
        };
        // The gateway is not asked for one that this host did not give out.
        let Some(attempt) = sign_ins.unseal(&attempt, now) else {
            let state = State::Unknown;
            return reply(Ok(Progress { state }));
        };
        let progress = match pasted {
            Some(pasted) => sign_ins.complete(&attempt, &pasted).await,
            None if step == "poll" => sign_ins.poll(&attempt).await,
            None => sign_ins.cancel(&attempt).await,
        };
        // The device that signed in need not wait for the next look to tell
        // the others.
        if progress
            .as_ref()
            .is_ok_and(|progress| progress.state.over())
        {
            self.look_for_sign_ins();
        }
        reply(progress)
    }

    /// Looks for the logins that the due `timers` watch.
    pub(super) fn watch_sign_ins(&self, timers: &[Timer]) -> Result<()> {
        let now = self.now();
        let due = self.run(|tx| {
            let protocol = tx.protocol();
            let mut due = false;
            for timer in timers {
                let kind = LocalTimerKind::SignInWatch;
                if timer.local(kind).is_some()
                    && protocol.take_timer(timer, now)?
                    && let Some(watch) = Watch::of(timer)
                {
                    // Set before the look, which may not come back.
                    protocol.set_timer(kind, watch.key, now + EVERY_MS)?;
                    due = true;
                }
            }
            Ok(due)
        })?;
        if due {
            self.look_for_sign_ins();
        }
        Ok(())
    }

    fn look_for_sign_ins(&self) {
        let Some(this) = self.this.upgrade() else {
            return;
        };
        self.host().spawn(Box::pin(async move {
            // The next look tries again.
            let _ = this.tell_sign_ins().await;
        }));
    }

    /// Tells the devices of the watched logins that signed in or may have, and
    /// watches no longer those that are over.
    pub(super) async fn tell_sign_ins(&self) -> Result<()> {
        // One look at a time, so that each login is told once.
        let _turn = self.sign_ins.lock().await;
        // Read before the gateway is asked, which knows of all these logins.
        let timers = self.run(|tx| tx.protocol().due_timers(i64::MAX, u32::MAX))?;
        let watches: Vec<_> = timers.iter().filter_map(Watch::of).collect();
        if watches.is_empty() {
            return Ok(());
        }
        let gateway = self.host().gateway_transport();
        let logins = match gateway {
            Some((transport, key)) => sign_in::report(transport, key, Vec::new()).await,
            None => None,
        };
        let (mut told, mut seen) = (HashSet::new(), Vec::new());
        for watch in watches {
            if logins.is_none() && self.now() < watch.until {
                continue;
            }
            let of = logins.iter().flatten();
            let of: Vec<_> = of
                .filter(|login| login.account.as_str() == watch.account)
                .collect();
            let is = |phase| of.iter().any(|login| login.phase == phase);
            if told.insert(watch.account) {
                if is(LoginPhase::Succeeded) {
                    self.signed_in(watch.account, true)?;
                } else if of.is_empty() || is(LoginPhase::OutcomeUnknown) {
                    // The gateway tells of none when it took the permission
                    // away or was restarted. One that had begun to finish may
                    // have signed in all the same.
                    self.signed_in(watch.account, false)?;
                }
                let ended = of.iter().filter(|login| !goes_on(login.phase));
                seen.extend(ended.map(|login| login.attempt.clone()));
            }
            if !of.iter().any(|login| goes_on(login.phase)) {
                self.run(|tx| {
                    let protocol = tx.protocol();
                    protocol.cancel_timer(LocalTimerKind::SignInWatch, watch.key)
                })?;
            }
        }
        if let Some((transport, key)) = gateway.filter(|_| !seen.is_empty()) {
            // So that a later login of the account is not taken for these.
            sign_in::report(transport, key, seen).await;
        }
        Ok(())
    }
}

/// A login that Home opened, as its timer's key names it.
struct Watch<'a> {
    key: &'a str,
    /// When Home gives up on a gateway that does not answer.
    until: i64,
    account: &'a str,
}

impl<'a> Watch<'a> {
    fn of(timer: &'a Timer) -> Option<Self> {
        let key = timer.local(LocalTimerKind::SignInWatch)?;
        let (until, account) = key.split_once(' ')?;
        Some(Self {
            key,
            until: until.parse().ok()?,
            account,
        })
    }
}

const fn goes_on(phase: LoginPhase) -> bool {
    matches!(
        phase,
        LoginPhase::Starting
            | LoginPhase::AwaitingInput
            | LoginPhase::Exchanging
            | LoginPhase::Cancelling
    )
}

fn read<T: DeserializeOwned>(body: &str) -> Option<T> {
    serde_json::from_str(body).ok()
}

fn reply<T: Serialize>(answer: std::result::Result<T, Refused>) -> Result<HomeResponse> {
    match answer {
        Ok(answer) => HomeResponse::encoded(200, &answer),
        Err(refused) => HomeResponse::encoded(422, &refused),
    }
}
