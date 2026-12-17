//! Codex alone listens. Bind before showing the URL, then check the exact
//! Host, request target and state before consuming the one-shot attempt.
use super::workflow::{
    CallbackQueryPolicy, LoopbackCallbackOutcome as Outcome, LoopbackCallbackPage,
    parse_http11_get_request, parse_loopback_callback_target,
};
use super::{Login, LoginError, OAuthError, SecretString, codex, pkce::Attempt};
use crate::auth::{
    LoginReplacement,
    custody::AccountFacts,
    oauth_orchestrator::{
        bind_loopback_listener, read_http11_request_head, write_all_before_deadline,
    },
};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

const PAGE: LoopbackCallbackPage<'static> = LoopbackCallbackPage {
    complete: "Login complete",
    rejected: "Login rejected",
    failed: "Login failed",
    headers: &[("Cache-Control", "no-store")],
};

#[cfg(test)]
fn refuse_pinned_test_loopback(ports: &[u16]) {
    assert!(
        ports.iter().all(|port| !codex::PORTS.contains(port)),
        "tests must not bind a pinned port"
    );
}

pub struct Browser {
    login: Login,
    listener: TcpListener,
    attempt: Attempt,
}
impl Login {
    pub async fn loopback(self) -> Result<Browser, OAuthError> {
        #[cfg(not(test))]
        let ports = codex::PORTS;
        #[cfg(test)]
        let ports = &[0];
        self.bind(ports).await
    }
    pub(crate) async fn bind(self, ports: &[u16]) -> Result<Browser, OAuthError> {
        if self.core.provider().kind() != "codex" {
            return Err(OAuthError::UnsupportedMode);
        }
        #[cfg(test)]
        refuse_pinned_test_loopback(ports);
        let (listener, port) = bind_loopback_listener(ports).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::AddrInUse {
                OAuthError::PortInUse
            } else {
                OAuthError::Transport
            }
        })?;
        let attempt = Attempt::new(
            &codex::Codex,
            format!("http://localhost:{port}/auth/callback"),
        )?;
        Ok(Browser {
            login: self,
            listener,
            attempt,
        })
    }
}
impl Browser {
    #[must_use]
    pub fn authorization_url(&self) -> SecretString {
        self.attempt.authorization_url()
    }
    fn parse(&self, head: &[u8]) -> Result<SecretString, OAuthError> {
        let req =
            parse_http11_get_request(std::str::from_utf8(head).map_err(|_| OAuthError::Malformed)?)
                .map_err(|_| OAuthError::Malformed)?;
        let callback = parse_loopback_callback_target(
            req.host,
            req.target,
            &self.attempt.redirect,
            CallbackQueryPolicy::codex(
                "openid profile email offline_access api.connectors.read api.connectors.invoke",
            ),
        )
        .map_err(|_| OAuthError::Malformed)?;
        self.attempt.correlate(callback)
    }
    pub async fn complete(self, policy: LoginReplacement) -> Result<AccountFacts, LoginError> {
        let deadline = self.attempt.deadline;
        loop {
            let (mut stream, peer) =
                tokio::time::timeout_at(deadline.into(), self.listener.accept())
                    .await
                    .map_err(|_| OAuthError::Expired)?
                    .map_err(|_| OAuthError::Transport)?;
            if !peer.ip().is_loopback() {
                continue;
            }
            let head = read_http11_request_head(
                &mut stream,
                8192,
                deadline.min(Instant::now() + Duration::from_secs(5)),
            )
            .await;
            let code = head
                .map_err(|_| OAuthError::Malformed)
                .and_then(|head| self.parse(&head));
            let code = match code {
                Ok(code) => code,
                Err(error) => {
                    let _ = write_all_before_deadline(
                        &mut stream,
                        &PAGE.response_bytes(Outcome::Rejected),
                        Instant::now() + Duration::from_secs(1),
                    )
                    .await;
                    if matches!(error, OAuthError::Refused { .. }) {
                        return Err(error.into());
                    }
                    continue;
                }
            };
            let authorization = self.attempt.authorize(code)?;
            let result = self.login.complete(authorization, policy).await;
            let page = PAGE.response_bytes(if result.is_ok() {
                Outcome::Complete
            } else {
                Outcome::Failed
            });
            let _ = write_all_before_deadline(
                &mut stream,
                &page,
                Instant::now() + Duration::from_secs(1),
            )
            .await;
            return result;
        }
    }
}
