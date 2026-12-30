//! Signing in to a provider account from an app (chapter 02 §4.7), and
//! telling every connected device of it.
//!
//! A device login finishes at the gateway by itself, also when the app that
//! started it is gone. So Home asks the gateway for its logins until none is
//! open, and keeps nothing but the time it stops asking.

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
                    let until = now.saturating_add(WATCH_MS).to_string();
                    self.run(|tx| {
                        let protocol = tx.protocol();
                        protocol.set_timer(LocalTimerKind::SignInWatch, &until, now + EVERY_MS)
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
            self.look_for_sign_ins(Vec::new());
        }
        reply(progress)
    }

    /// Takes the due `timers` and looks for the logins they watch.
    pub(super) fn watch_sign_ins(&self, timers: &[Timer]) -> Result<()> {
        let now = self.now();
        let watched = self.run(|tx| {
            let protocol = tx.protocol();
            let mut watched = Vec::new();
            for timer in timers {
                let Some(until) = timer.local(LocalTimerKind::SignInWatch) else {
                    continue;
                };
                if protocol.take_timer(timer, now)?
                    && until.parse::<i64>().is_ok_and(|until| now < until)
                {
                    // Set before the look, which may not come back.
                    let next = now + EVERY_MS;
                    protocol.set_timer(LocalTimerKind::SignInWatch, until, next)?;
                    watched.push(until.to_owned());
                }
            }
            Ok(watched)
        })?;
        if !watched.is_empty() {
            self.look_for_sign_ins(watched);
        }
        Ok(())
    }

    /// Tells the devices of the logins that ended, and stops the watches
    /// `watched` when none is left.
    fn look_for_sign_ins(&self, watched: Vec<String>) {
        let Some(this) = self.this.upgrade() else {
            return;
        };
        self.host().spawn(Box::pin(async move {
            // The next look tries again.
            let _ = this.tell_sign_ins(&watched).await;
        }));
    }

    pub(super) async fn tell_sign_ins(&self, watched: &[String]) -> Result<()> {
        // One look at a time, so that each login is told once.
        let _turn = self.sign_ins.lock().await;
        let Some((transport, key)) = self.host().gateway_transport() else {
            return Ok(());
        };
        let Some(logins) = sign_in::report(transport, key, Vec::new()).await else {
            return Ok(());
        };
        let (mut open, mut ended) = (false, Vec::new());
        for login in logins {
            let known = match login.phase {
                LoginPhase::Succeeded => Some(true),
                LoginPhase::OutcomeUnknown => Some(false),
                LoginPhase::Failed | LoginPhase::Cancelled | LoginPhase::Expired => None,
                LoginPhase::Starting
                | LoginPhase::AwaitingInput
                | LoginPhase::Exchanging
                | LoginPhase::Cancelling => {
                    open = true;
                    continue;
                }
            };
            if let Some(known) = known {
                self.signed_in(login.account.as_str(), known)?;
            }
            ended.push(login.attempt);
        }
        // A login the gateway still tells of would be told to the devices
        // again.
        let settled = ended.is_empty() || sign_in::report(transport, key, ended).await.is_some();
        if !open && settled {
            self.run(|tx| {
                let protocol = tx.protocol();
                let mut watched = watched.iter();
                watched.try_for_each(|key| protocol.cancel_timer(LocalTimerKind::SignInWatch, key))
            })?;
        }
        Ok(())
    }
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
