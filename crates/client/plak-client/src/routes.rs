//! The host's JSON routes beside `/wire`. Bodies stay JSON values: the
//! routes are documented in the integrating guide, not typed in
//! `plakd-wire-types`.

use serde_json::Value;

use crate::call::{json, refusal};
use crate::transport;
use crate::{Call, Host, Result};

/// `GET` a JSON route. The gateway routes also answer `503` with a body.
pub async fn get(host: &Host, path: &str) -> Result<Value> {
    Ok(Call::get(path).send(host).await?.value)
}

/// `POST` a JSON route with `body`.
pub async fn post(host: &Host, path: &str, body: &Value) -> Result<Value> {
    Ok(Call::post(path, body.clone()).send(host).await?.value)
}

/// The settings document and its revision: `{"revision", "document"}`.
pub async fn settings(host: &Host) -> Result<Value> {
    get(host, "/api/settings").await
}

/// Pushes `document` over `revision`; returns the new revision.
pub async fn put_settings(host: &Host, revision: &str, document: &Value) -> Result<String> {
    let call = Call::put("/api/settings", revision.to_owned(), document.clone());
    Ok(call.send(host).await?.revision.unwrap_or_default())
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

#[cfg(test)]
mod tests {
    use super::json;
    use crate::{Error, Reply};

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
