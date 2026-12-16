//! SuperGrok side requests over loopback TLS: path, OAuth costume, permit
//! and authorization order, and refusal before the socket.

use crate::families::responses::{ResponsesRetrievalErrorKind, ResponsesRetrievalQuery};

use super::*;

fn x_search() -> ResponsesRetrievalQuery {
    ResponsesRetrievalQuery::PostSearch {
        query: "Rust programming language release".to_owned(),
        handles: vec!["rustlang".to_owned()],
        from_date: None,
        to_date: None,
    }
}

fn x_search_sse() -> String {
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_search",
            "status": "completed",
            "model": XAI_GROK_PRIMARY_CODING_MODEL,
            "output": [
                {"type": "x_search_call", "id": "xs_1", "status": "completed",
                 "action": {"type": "search", "sources": [
                     {"type": "url", "url": "https://x.com/rustlang/status/1"}]}},
                {"type": "message", "role": "assistant", "status": "completed", "content": [
                    {"type": "output_text", "text": "Rust 1.99 is out.", "annotations": []}]},
            ],
            "usage": {"input_tokens": 40, "output_tokens": 8, "total_tokens": 48},
        },
    });
    format!("event: response.completed\ndata: {completed}\n\n")
}

#[tokio::test]
async fn search_refreshes_once_on_401_and_never_follows_redirects() -> TestResult {
    for status in ["200 OK", "401 Unauthorized", "307 Temporary Redirect"] {
        let (_temp, auth, peer) = seeded(3600).await?;
        exchange(&peer, [catalog()], auth.refresh_catalog())
            .await?
            .0?;
        let route = auth.test_subscription_route(crate::xai::XaiOrigin::new(
            peer.origin.trim_end_matches('/').to_owned(),
        )?)?;
        let gate = subscription_gate()?;
        let model = XaiLanguageModel::new(primary_resolved(route)?, peer.client.clone())?
            .with_subscription_request_gate(gate.clone())?;
        let foreign = test_endpoint().await?;
        let denied = http_response("401 Unauthorized", b"{}");
        let replies = if status.starts_with("307") {
            vec![response(
                status,
                "application/json",
                b"{}",
                &format!("Location: {}wrong\r\n", foreign.origin),
            )]
        } else {
            vec![
                denied.clone(),
                json_reply(
                    &json!({"access_token":"rotated-access", "refresh_token":"rotated-refresh", "expires_in":3600}),
                ),
                catalog(),
                if status.starts_with("401") {
                    denied
                } else {
                    response(status, "text/event-stream", x_search_sse().as_bytes(), "")
                },
            ]
        };
        let cancel = plakous_model::CancellationToken::new();
        let model = Arc::new(model);
        let retrieval = model.retrieval();
        let (result, requests) = exchange(
            &foreign,
            [],
            exchange(&peer, replies, retrieval.retrieve(x_search(), &cancel)),
        )
        .await?
        .0?;
        let first = &requests[0];
        assert!(first.starts_with(&format!(
            "POST {} HTTP/1.1\r\n",
            crate::xai::SUPERGROK_RESPONSES_PATH
        )));
        assert!(first.contains("authorization: Bearer fixture-access\r\n"));
        assert!(first.contains("x-xai-token-auth: xai-grok-cli\r\n"));
        assert!(first.contains("x-authenticateresponse: authenticate-response\r\n"));
        if status.starts_with("307") {
            assert!(result.is_err());
            continue;
        }
        assert!(requests[1].starts_with("POST /oauth2/token HTTP/1.1\r\n"));
        assert!(requests[1].contains("refresh_token=fixture-refresh"));
        assert!(requests[2].starts_with(&format!("GET {CATALOG_PATH} HTTP/1.1\r\n")));
        assert!(requests[3].contains("authorization: Bearer rotated-access\r\n"));
        assert_eq!(model.renewal_floor_for_test(), None, "renewal settled");
        assert_eq!(
            gate.snapshot()?
                .class(SubscriptionRequestClass::Inference)
                .dispatched(),
            2
        );
        if status.starts_with("401") {
            assert_eq!(
                result.err().ok_or("second rejection succeeded")?.kind(),
                ResponsesRetrievalErrorKind::Unauthorized
            );
        } else {
            assert_eq!(result?.text, "Rust 1.99 is out.");
        }
    }
    Ok(())
}
