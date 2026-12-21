//! The host's JSON routes beside `/wire`. Bodies stay JSON values: the
//! routes are documented in the integrating guide, not typed in
//! `plakd-wire-types`.

use serde_json::Value;

use crate::transport::{self, Reply};
use crate::{Error, Host, Result};

/// The body of a `200`, or of a `503` that carries a JSON object: the
/// gateway routes answer `503` with one. A `503` without one, such as an
/// ingress's, is an HTTP error like any other status.
fn json(path: &str, reply: &Reply, accept: &[u16]) -> Result<Value> {
    let text = String::from_utf8_lossy(&reply.body).into_owned();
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

/// `GET` a JSON route. The gateway routes also answer `503` with a body.
pub async fn get(host: &Host, path: &str) -> Result<Value> {
    let reply = transport::http(host, "GET", path, &[], None).await?;
    json(path, &reply, &[200, 503])
}

/// `POST` a JSON route with `body`.
pub async fn post(host: &Host, path: &str, body: &Value) -> Result<Value> {
    let reply =
        transport::http(host, "POST", path, &[], Some(body.to_string().into_bytes())).await?;
    // A gateway refresh can take effect before the gateway becomes unreachable.
    json(path, &reply, &[200])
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

/// The owner's diagnostics read, `GET /admin/diagnostics`.
pub async fn diagnostics(host: &Host) -> Result<Value> {
    let path = "/admin/diagnostics";
    let reply = transport::admin(host, "GET", path, None).await?;
    json(path, &reply, &[200])
}

/// The export document of `session` as the host wrote it, byte for byte.
pub async fn export(host: &Host, session: &str) -> Result<Vec<u8>> {
    let path = format!("/admin/sessions/{session}/export");
    let reply = transport::admin(host, "GET", &path, None).await?;
    if reply.status != 200 {
        return Err(refusal(&path, &reply));
    }
    Ok(reply.body)
}

/// Restores `document` as a new session: `{"kind": "created", "session",
/// "tree_id"}`, or `{"kind": "pending", "tree_id"}` while the new tree has
/// not acknowledged its genesis.
pub async fn import(host: &Host, document: Vec<u8>) -> Result<Value> {
    let path = "/admin/import";
    let reply = transport::admin(host, "POST", path, Some(document)).await?;
    if !matches!(reply.status, 200 | 202) {
        return Err(refusal(path, &reply));
    }
    json(path, &reply, &[200, 202])
}

/// An admin route's refusal: its `{error, message}` body says why.
fn refusal(path: &str, reply: &Reply) -> Error {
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
    use super::{Reply, json};
    use crate::Error;

    fn reply(status: u16, body: &str) -> Reply {
        Reply {
            status,
            etag: None,
            body: body.as_bytes().to_vec(),
        }
    }

    /// A gateway's `503` reads as its body; an empty or HTML `503` from an
    /// ingress is an HTTP error, not a decode error.
    #[test]
    fn only_a_json_503_reads_as_a_body() {
        let accept = [200, 503];
        assert!(json("/api/runners/status", &reply(503, "{}"), &accept).is_err());
        let gateway = json(
            "/api/gateway/status",
            &reply(503, r#"{"state":"down"}"#),
            &accept,
        );
        assert_eq!(gateway.ok(), Some(serde_json::json!({"state": "down"})));
        for body in ["", "<html>Service Unavailable</html>", "\"down\""] {
            let read = json("/api/gateway/status", &reply(503, body), &accept);
            assert!(
                matches!(read, Err(Error::Http { status: 503, .. })),
                "{body:?}: {read:?}"
            );
        }
        assert!(matches!(
            json("/api/x", &reply(200, ""), &accept),
            Err(Error::Decode(_))
        ));
    }
}
