//! The host's JSON routes beside `/wire`. Bodies stay JSON values: the
//! routes are documented in the integrating guide, not typed in
//! `plakd-wire-types`.

use serde_json::Value;

use crate::transport::{self, Reply};
use crate::{Error, Host, Result};

fn json(path: &str, reply: &Reply, accept: &[u16]) -> Result<Value> {
    let text = String::from_utf8_lossy(&reply.body).into_owned();
    if !accept.contains(&reply.status) {
        return Err(Error::Http {
            status: reply.status,
            path: path.to_owned(),
            body: text.chars().take(200).collect(),
        });
    }
    serde_json::from_str(&text).map_err(|error| Error::Protocol(format!("{path}: {error}")))
}

/// `GET` a JSON route. The gateway routes also answer `503` with a body.
pub async fn get(host: &Host, path: &str) -> Result<Value> {
    let reply = transport::http(host, "GET", path, &[], None).await?;
    json(path, &reply, &[200, 503])
}

/// `POST` a JSON route with `body`.
pub async fn post(host: &Host, path: &str, body: &Value) -> Result<Value> {
    let reply =
        transport::http(host, "POST", path, &[], Some(body.to_string().into_bytes())).await?;
    json(path, &reply, &[200, 503])
}

/// The settings document and its revision: `{"revision", "document"}`.
pub async fn settings(host: &Host) -> Result<Value> {
    let reply = transport::http(host, "GET", "/api/settings", &[], None).await?;
    json("/api/settings", &reply, &[200])
}

/// Pushes `document` over `revision`; returns the new revision.
pub async fn put_settings(host: &Host, revision: &str, document: &Value) -> Result<String> {
    let reply = transport::http(
        host,
        "PUT",
        "/api/settings",
        &[("if-match", format!("\"{revision}\""))],
        Some(document.to_string().into_bytes()),
    )
    .await?;
    match reply.status {
        200 | 204 => Ok(reply.etag.unwrap_or_default().trim_matches('"').to_owned()),
        status => Err(Error::Http {
            status,
            path: "/api/settings".into(),
            body: match status {
                412 => "the settings changed since that revision; read them again".into(),
                _ => String::from_utf8_lossy(&reply.body)
                    .chars()
                    .take(200)
                    .collect(),
            },
        }),
    }
}
