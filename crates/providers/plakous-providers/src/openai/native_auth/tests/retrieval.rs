//! The Codex search side request over loopback TLS: path, headers, permit
//! and authorization order, and refusal before the socket.

use crate::auth::subscription_limit::SubscriptionRequestClass;
use crate::exchange::attempt::ReplaySafety;
use crate::families::responses::{ResponsesRetrievalErrorKind, ResponsesRetrievalQuery};

use super::*;

const MODEL: &str = "gpt-5.6-luna";

fn search(query: &str) -> ResponsesRetrievalQuery {
    ResponsesRetrievalQuery::WebSearch {
        query: query.to_owned(),
        allowed_domains: Vec::new(),
        blocked_domains: Vec::new(),
    }
}

#[test]
fn codex_search_refuses_post_search_and_excluded_domains() {
    for query in [
        ResponsesRetrievalQuery::PostSearch {
            query: "rust".to_owned(),
            handles: Vec::new(),
            from_date: None,
            to_date: None,
        },
        ResponsesRetrievalQuery::WebSearch {
            query: "rust".to_owned(),
            allowed_domains: Vec::new(),
            blocked_domains: vec!["example.com".to_owned()],
        },
    ] {
        assert_eq!(
            crate::openai::codex_search::refuse_unexpressible(&query).map(|error| error.kind()),
            Some(ResponsesRetrievalErrorKind::InvalidRequest)
        );
    }
    assert!(crate::openai::codex_search::refuse_unexpressible(&search("rust")).is_none());
    let allowed = ResponsesRetrievalQuery::WebSearch {
        query: "rust".to_owned(),
        allowed_domains: vec!["rust-lang.org".to_owned()],
        blocked_domains: Vec::new(),
    };
    assert!(crate::openai::codex_search::refuse_unexpressible(&allowed).is_none());
}

const WRAPPED_OVERLOAD_BODY: &[u8] = br#"{"error":{"message":"authentication failed (status=503): {\"error\":\"Too many concurrent requests\"}","type":"authentication_error","param":null,"code":null}}"#;

#[tokio::test]
async fn search_retries_once_but_only_credential_rejections_rotate_access() -> TestResult {
    for (overload, rejected_again) in [(true, false), (false, false), (false, true)] {
        let (_temp, auth, peer) = seeded("search-account", 3600).await?;
        let catalog = json_reply(&json!({"models":[catalog_model_value(MODEL)]}));
        let resolver = CodexModelResolver::new_for_test(
            auth.clone(),
            peer.client.clone(),
            StandardOpenAiHttpConfig::default(),
        )?;
        exchange(&peer, [catalog.clone()], resolver.refresh_catalog())
            .await?
            .0?;
        let (_, _, retrieval, _) = resolver.resolve_with_retrieval(MODEL)?;
        let denied = http_response("401 Unauthorized", b"{}");
        let mut replies = if overload {
            vec![response(
                "401 Unauthorized",
                "application/json",
                WRAPPED_OVERLOAD_BODY,
                "Retry-After: 0\r\n",
            )]
        } else {
            vec![
                denied.clone(),
                json_reply(&json!({"access_token":"new-access","refresh_token":"new-refresh"})),
                json_reply(&json!({"sub":"fixture-subject"})),
                catalog,
            ]
        };
        replies.push(if rejected_again {
            denied
        } else {
            json_reply(&json!({"output":"Rust shipped.","results":[]}))
        });
        let (result, requests) = exchange(
            &peer,
            replies,
            retrieval.retrieve(search("rust"), &plakous_model::CancellationToken::new()),
        )
        .await?;
        if rejected_again {
            assert_eq!(
                result.err().ok_or("repeated 401 succeeded")?.kind(),
                ResponsesRetrievalErrorKind::Unauthorized
            );
        } else {
            assert_eq!(result?.text, "Rust shipped.");
        }
        let first = &requests[0];
        let last = requests.last().ok_or("missing retry")?;
        for request in [first, last] {
            assert!(request.starts_with("POST /backend-api/codex/alpha/search HTTP/1.1\r\n"));
            assert!(request.contains("chatgpt-account-id: search-account\r\n"));
            assert!(request.contains("originator: plak\r\n"));
            let (_, body) = request.split_once("\r\n\r\n").ok_or("missing body")?;
            assert_eq!(
                crate::openai::classify_codex_search_body(body.as_bytes()),
                ReplaySafety::CostOnly
            );
        }
        assert!(first.contains("authorization: Bearer fixture-access\r\n"));
        if overload {
            assert!(last.contains("authorization: Bearer fixture-access\r\n"));
        } else {
            assert!(requests[1].starts_with("POST /oauth/token HTTP/1.1\r\n"));
            assert!(requests[2].starts_with("GET /api/accounts/oauth/userinfo HTTP/1.1\r\n"));
            assert!(requests[3].contains(OPENAI_CODEX_MODELS_PATH));
            assert!(last.contains("authorization: Bearer new-access\r\n"));
        }
        let gate = auth.request_gate.as_ref().ok_or("missing gate")?;
        assert_eq!(
            gate.snapshot()?
                .class(SubscriptionRequestClass::Inference)
                .dispatched(),
            2
        );
    }
    Ok(())
}
