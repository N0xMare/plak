use super::*;
use crate::auth::custody::CredentialField;
use crate::registry::models::{Listed, ModelRow, bundled};

fn fields(name: &'static str, value: &str) -> CredentialFields {
    let mut fields = CredentialFields::new();
    fields.push(name, CredentialField::exact(value.as_bytes().to_vec()));
    fields
}

#[test]
fn registry_catalog_endpoints_are_their_pins() {
    for (endpoint, url) in [
        (
            ANTHROPIC_MODELS,
            "https://api.anthropic.com/v1/models?limit=1000&after_id=a",
        ),
        (OPENAI_MODELS, "https://api.openai.com/v1/models"),
        (XAI_MODELS, "https://api.x.ai/v1/models"),
    ] {
        let pins = std::slice::from_ref(&endpoint.pin);
        assert!(pinned_url(pins, "GET", url).is_ok(), "{url}");
        let off = url.replace("/v1/models", "/v1/models/x");
        assert!(pinned_url(pins, "GET", &off).is_err(), "{off}");
        assert!(pinned_url(pins, "POST", url).is_err(), "{url}");
    }
}

#[test]
fn registry_catalog_pages_parse_ids_and_cursors_strictly() {
    let page =
        br#"{"data":[{"id":"a"},{"id":"ft:bad/id"},{"id":"b"}],"has_more":true,"last_id":"b"}"#;
    assert_eq!(
        parse_page(Paging::AfterId, page).unwrap(),
        (vec!["a".to_owned(), "b".to_owned()], Some("b".to_owned()))
    );
    for (paging, body) in [
        // A cursor that is not the last row, or no cursor, while paging.
        (
            Paging::AfterId,
            &br#"{"data":[{"id":"a"}],"has_more":true,"last_id":"z"}"#[..],
        ),
        (Paging::AfterId, br#"{"data":[{"id":"a"}],"has_more":true}"#),
        // A single-page provider announcing another page.
        (Paging::Single, br#"{"data":[{"id":"a"}],"has_more":true}"#),
        (
            Paging::Single,
            br#"{"data":[{"id":"a"}],"next_cursor":"x"}"#,
        ),
        (Paging::Single, br#"{"models":[{"id":"a"}],"after":"a"}"#),
        (Paging::Single, br#"{"data":[{"name":"a"}]}"#),
        (Paging::Single, b"[]"),
    ] {
        assert!(
            parse_page(paging, body).is_err(),
            "{}",
            String::from_utf8_lossy(body)
        );
    }
    assert_eq!(
        parse_page(
            Paging::Single,
            br#"{"models":[{"id":"grok-4.7"}],"next_cursor":""}"#
        )
        .unwrap()
        .0,
        ["grok-4.7"]
    );
}

#[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
mod loopback {
    use super::*;
    use crate::test_http::{http_response, serve};

    #[tokio::test]
    async fn registry_anthropic_listing_pages_and_merges_without_raising_facts() {
        // The live row claims a larger window and output limit than reviewed.
        let first = br#"{"data":[{"id":"claude-opus-5-5","max_input_tokens":9000000,"max_tokens":999999,"capabilities":{"effort":{"supported":true}}},{"id":"claude-new-9"}],"has_more":true,"last_id":"claude-new-9"}"#;
        let second = br#"{"data":[{"id":"claude-haiku-5-5"}],"has_more":false,"last_id":"claude-haiku-5-5"}"#;
        let (client, dial, server) = serve(vec![
            http_response("200 OK", first),
            http_response("200 OK", second),
        ])
        .await;
        let ids = list_from(
            &ANTHROPIC_MODELS,
            &client,
            &dial,
            fields("x-api-key", "plak-test-key"),
        )
        .await
        .unwrap();
        assert_eq!(ids, ["claude-opus-5-5", "claude-new-9", "claude-haiku-5-5"]);
        let requests = server.await.unwrap();
        let heads: Vec<_> = requests.iter().map(|r| r.to_ascii_lowercase()).collect();
        assert!(
            heads[0].starts_with("get /v1/models?limit=1000 "),
            "{}",
            requests[0]
        );
        assert!(
            heads[1].starts_with("get /v1/models?limit=1000&after_id=claude-new-9 "),
            "{}",
            requests[1]
        );
        for head in &heads {
            assert!(head.contains("x-api-key: plak-test-key"), "{head}");
            assert!(head.contains("anthropic-version: 2023-06-01"), "{head}");
            assert!(head.contains("accept: application/json"), "{head}");
            assert!(!head.contains("authorization"), "{head}");
        }

        let tables = bundled().unwrap();
        let merged = tables.merge(ANTHROPIC_MODELS.table, &ids).unwrap();
        let Listed::Reviewed(ModelRow::AnthropicApi(opus)) = merged[0] else {
            panic!("reviewed row")
        };
        assert_eq!(
            (opus.max_input_tokens, opus.max_tokens),
            (1_000_000, 128_000)
        );
        assert_eq!(merged[1], Listed::Unreviewed("claude-new-9"));
    }

    #[tokio::test]
    async fn registry_xai_listing_sends_the_bearer_and_refuses_another_page() {
        let body = br#"{"data":[{"id":"grok-4.7"}],"has_more":true}"#;
        let (client, dial, server) = serve(vec![http_response("200 OK", body)]).await;
        let error = list_from(
            &XAI_MODELS,
            &client,
            &dial,
            fields("authorization", "Bearer k"),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("another page"), "{error}");
        let head = server.await.unwrap().remove(0).to_ascii_lowercase();
        assert!(head.starts_with("get /v1/models "), "{head}");
        assert!(head.contains("authorization: bearer k"), "{head}");
    }

    #[tokio::test]
    async fn registry_catalog_refuses_wrong_fields_and_off_pin_urls_unsent() {
        let (client, dial, server) = serve(Vec::new()).await;
        for wrong in [
            fields("authorization", "Bearer k"),
            CredentialFields::new(),
            {
                let mut both = fields("x-api-key", "k");
                both.push(
                    "authorization",
                    CredentialField::exact(b"Bearer k".to_vec()),
                );
                both
            },
        ] {
            let error = list_from(&ANTHROPIC_MODELS, &client, &dial, wrong).await;
            assert!(matches!(error, Err(CatalogError::Credential)), "{error:?}");
        }
        let headers = credential_headers(&["authorization"], fields("authorization", "B")).unwrap();
        for path in [
            "/v1/models/../responses",
            "/v1/models?after=x",
            "/v1/responses",
        ] {
            let get = Get {
                pins: std::slice::from_ref(&XAI_MODELS.pin),
                origin: XAI_MODELS.pin.origin,
                path,
            };
            let error = get
                .send(&client, &dial, headers.clone(), budget().unwrap(), false)
                .await;
            assert!(matches!(error, Err(CatalogError::OffPin)), "{path}");
        }
        // A pinned URL without the pin's credential header is refused too.
        let get = Get {
            pins: std::slice::from_ref(&XAI_MODELS.pin),
            origin: XAI_MODELS.pin.origin,
            path: "/v1/models",
        };
        let error = get
            .send(&client, &dial, HeaderMap::new(), budget().unwrap(), false)
            .await;
        assert!(matches!(error, Err(CatalogError::Credential)), "{error:?}");
        assert_eq!(server.await.unwrap(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn registry_catalog_maps_an_error_status() {
        let (client, dial, _server) = serve(vec![http_response("401 Unauthorized", b"{}")]).await;
        let error = list_from(
            &OPENAI_MODELS,
            &client,
            &dial,
            fields("authorization", "Bearer k"),
        )
        .await;
        assert!(matches!(error, Err(CatalogError::Status(401))), "{error:?}");
    }
}
