//! Calls of the host's JSON routes, without the HTTP: a window's go through
//! [`Call::send`], and a page brings the browser's own.

use std::fmt;

use serde_json::Value;

use crate::{Error, Result};

/// The routes to sign in to a provider account.
const SIGN_IN: &str = "/api/gateway/sign-in/";

/// One request to a JSON route. It needs `Origin` and the host's credentials.
#[derive(Clone, Eq, PartialEq)]
pub struct Call {
    pub method: &'static str,
    pub path: String,
    /// The revision to change, for `If-Match`.
    pub revision: Option<String>,
    pub body: Option<Value>,
}

/// One request's answer: its status, `ETag` and body.
#[derive(Clone)]
pub struct Reply {
    pub status: u16,
    pub etag: Option<String>,
    pub body: Vec<u8>,
}

/// What a route answered.
#[derive(Clone, Eq, PartialEq)]
pub struct Body {
    /// Null when the route answered without one.
    pub value: Value,
    pub revision: Option<String>,
}

/// `body`, unless it is of one sign-in: that has the link, the short code or
/// what the user pasted, which nobody may find in a log.
fn shown(body: &Value) -> &dyn fmt::Debug {
    match body.get("attempt") {
        Some(_) => &"[a sign-in]",
        None => body,
    }
}

impl fmt::Debug for Call {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut call = formatter.debug_struct("Call");
        call.field("method", &self.method)
            .field("path", &self.path)
            .field("revision", &self.revision)
            .field("body", &self.body.as_ref().map(shown))
            .finish()
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut body = formatter.debug_struct("Body");
        body.field("value", shown(&self.value))
            .field("revision", &self.revision)
            .finish()
    }
}

impl Call {
    pub fn get(path: impl Into<String>) -> Self {
        Self {
            method: "GET",
            path: path.into(),
            revision: None,
            body: None,
        }
    }

    pub fn post(path: impl Into<String>, body: Value) -> Self {
        Self {
            method: "POST",
            body: Some(body),
            ..Self::get(path)
        }
    }

    /// Saves `body` over `revision`.
    pub fn put(path: impl Into<String>, revision: String, body: Value) -> Self {
        Self {
            method: "PUT",
            revision: Some(revision),
            ..Self::post(path, body)
        }
    }

    /// The `If-Match` header.
    pub fn if_match(&self) -> Option<String> {
        self.revision
            .as_ref()
            .map(|revision| format!("\"{revision}\""))
    }

    /// Reads the answer to this call. Only the gateway routes tell something
    /// with a `503`, and only a sign-in's why it was refused with a `422`.
    pub fn read(&self, reply: &Reply) -> Result<Body> {
        let etag = reply.etag.as_deref();
        let revision = etag.map(|etag| etag.trim_matches('"').to_owned());
        let value = match reply.status {
            401 | 403 => {
                return Err(Error::Auth {
                    status: reply.status,
                });
            }
            204 if self.method != "GET" => Value::Null,
            422 if self.path.starts_with(SIGN_IN) => json(&self.path, reply, &[422])?,
            200 | 503 => json(&self.path, reply, &[200, 503])?,
            412 => {
                return Err(Error::Http {
                    status: 412,
                    path: self.path.clone(),
                    body: "it changed since that revision; read it again".into(),
                });
            }
            _ => return Err(refusal(&self.path, reply)),
        };
        Ok(Body { value, revision })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn send(&self, host: &crate::Host) -> Result<Body> {
        let headers = self.if_match().map(|revision| ("if-match", revision));
        let body = self.body.as_ref().map(|body| body.to_string().into_bytes());
        let reply =
            crate::transport::http(host, self.method, &self.path, headers.as_slice(), body).await?;
        self.read(&reply)
    }
}

/// The body of a `200`, or of a `503` that carries a JSON object: the
/// gateway routes answer `503` with one. A `503` without one, such as an
/// ingress's, is an HTTP error like any other status.
pub(crate) fn json(path: &str, reply: &Reply, accept: &[u16]) -> Result<Value> {
    let text = String::from_utf8_lossy(&reply.body);
    let http = || Error::Http {
        status: reply.status,
        path: path.to_owned(),
        body: text.chars().take(200).collect(),
    };
    if !accept.contains(&reply.status) {
        return Err(http());
    }
    if reply.status == 503 {
        if !path.starts_with("/api/gateway/") {
            return Err(http());
        }
        return serde_json::from_str::<Value>(&text)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(http);
    }
    serde_json::from_str(&text).map_err(|error| Error::Decode(error.into()))
}

/// A route's refusal: its `{error, message}` body says why.
pub(crate) fn refusal(path: &str, reply: &Reply) -> Error {
    let text = String::from_utf8_lossy(&reply.body);
    let body = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| value["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| text.chars().take(200).collect());
    Error::Http {
        status: reply.status,
        path: path.to_owned(),
        body,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_call_reads_its_body_and_revision_or_why_the_host_refused() {
        let read = |status, body: &str| {
            let call = Call::put("/api/settings", "7".into(), json!({}));
            assert_eq!(call.if_match().unwrap(), "\"7\"");
            call.read(&Reply {
                status,
                etag: Some("\"8\"".into()),
                body: body.into(),
            })
        };
        let body = |value| Body {
            value,
            revision: Some("8".into()),
        };
        assert_eq!(read(200, "{\"a\":1}").unwrap(), body(json!({"a": 1})));
        assert_eq!(read(204, "").unwrap(), body(Value::Null));
        assert!(matches!(read(200, ""), Err(Error::Decode(_))));
        assert!(matches!(read(403, ""), Err(Error::Auth { status: 403 })));
        for (status, sent, told) in [
            (422, r#"{"error":"invalid","message":"no name"}"#, "no name"),
            (500, "oops", "oops"),
            (412, "", "it changed since that revision; read it again"),
            (503, "{}", "{}"),
        ] {
            let Err(Error::Http {
                status: got, body, ..
            }) = read(status, sent)
            else {
                panic!("{status} is no refusal");
            };
            assert_eq!((got, &*body), (status, told));
        }
    }

    #[test]
    fn only_a_write_may_have_nothing_to_tell_and_only_the_gateway_tells_with_a_503() {
        let read = |call: Call, status, body: &str| {
            let (etag, body) = (None, body.into());
            call.read(&Reply { status, etag, body })
                .map(|body| body.value)
        };
        let http = |read, expected: u16| {
            assert!(matches!(read, Err(Error::Http { status, .. }) if status == expected));
        };
        let accounts = || Call::get("/api/gateway/accounts");
        let refresh = || Call::post("/api/gateway/accounts/refresh", json!({}));
        http(read(accounts(), 204, ""), 204);
        assert_eq!(read(refresh(), 204, "").unwrap(), Value::Null);
        let down = json!({"state": "down"});
        assert_eq!(read(accounts(), 503, &down.to_string()).unwrap(), down);
        http(read(accounts(), 503, "<html>"), 503);
        let refused = json!({"error": "not_permitted", "message": "no", "caller": "home"});
        let start = || Call::post("/api/gateway/sign-in/start", json!({}));
        assert_eq!(read(start(), 422, &refused.to_string()).unwrap(), refused);
        http(read(accounts(), 422, &refused.to_string()), 422);
        http(read(Call::get("/api/machines"), 503, "{}"), 503);
    }

    #[test]
    fn nothing_of_a_sign_in_can_get_into_a_log() {
        let asked = json!({"attempt": "ATTEMPT", "pasted": "PASTED"});
        let told = json!({"attempt": "ATTEMPT", "url": "LINK", "user_code": "CODE"});
        let call = Call::post("/api/gateway/sign-in/complete", asked);
        let body = Body {
            value: told,
            revision: None,
        };
        let logged = format!("{call:?} {body:?}");
        for secret in ["ATTEMPT", "PASTED", "LINK", "CODE"] {
            assert!(!logged.contains(secret), "{logged}");
        }
        assert!(logged.contains("sign-in/complete"));
        let other = Call::post("/api/settings", json!({"a": 1}));
        assert!(format!("{other:?}").contains("Number(1)"));
    }
}
