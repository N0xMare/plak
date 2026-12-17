use super::*;
use crate::auth::custody::CredentialField;
use crate::registry::pins::pinned_url;

fn key() -> CredentialFields {
    let mut fields = CredentialFields::new();
    fields.push(
        "authorization",
        CredentialField::exact(b"Bearer or-k".to_vec()),
    );
    fields
}

const MODELS: &[u8] = br#"{"data":[
  {"id":"other/model","canonical_slug":"other/model","context_length":1,"supported_parameters":[]},
  {"id":"acme/coder:free","canonical_slug":"acme/coder-2026","context_length":200000,
   "supported_parameters":["tools","tool_choice","max_tokens","reasoning"],
   "reasoning":{"supported_efforts":["low","high"],"default_enabled":null},
   "architecture":{"input_modalities":["text","image"]},"pricing":{"prompt":"0"}}]}"#;

const ENDPOINTS: &[u8] = br#"{"data":{"id":"acme/coder:free","endpoints":[
  {"tag":"a/fast","provider_name":"A","supported_parameters":["tools","tool_choice","max_tokens","reasoning"],
   "context_length":200000,"max_completion_tokens":20000,"supports_tool_choice":{"auto":true}},
  {"tag":"b/cheap","provider_name":"B","supported_parameters":["tools","max_tokens"],
   "max_prompt_tokens":50000,"max_completion_tokens":8192},
  {"tag":"c/dup","provider_name":"C","supported_parameters":["max_tokens"],"max_completion_tokens":1},
  {"tag":"c/dup","provider_name":"C","supported_parameters":["max_tokens"],"max_completion_tokens":2}]}}"#;

fn evidence() -> ModelEvidence {
    let row = catalog_row(&parse::<ModelsDoc>(MODELS).unwrap(), "acme/coder:free").unwrap();
    ModelEvidence {
        model: "acme/coder:free".to_owned(),
        context_length: row.context_length,
        supported_parameters: row.supported_parameters,
        reasoning: row.reasoning,
        image_input: true,
        endpoints: unambiguous(parse::<EndpointsDoc>(ENDPOINTS).unwrap().data.endpoints).unwrap(),
    }
}

#[test]
fn registry_openrouter_pins_cover_catalog_and_endpoint_lists_only() {
    let base = "https://openrouter.ai/api/v1/models";
    for url in [
        base.to_owned(),
        format!("{base}/acme/coder%3Afree/endpoints"),
    ] {
        assert!(
            pinned_url(OPENROUTER_CATALOG_PINS, "GET", &url).is_ok(),
            "{url}"
        );
    }
    for url in [
        format!("{base}/acme/endpoints"),
        format!("{base}/acme/../endpoints"),
        format!("{base}?limit=1"),
        "https://openrouter.ai/api/v1/chat/completions".to_owned(),
    ] {
        assert!(
            pinned_url(OPENROUTER_CATALOG_PINS, "GET", &url).is_err(),
            "{url}"
        );
    }
}

#[test]
fn registry_openrouter_documents_are_strict() {
    assert!(parse::<ModelsDoc>(br#"{"data":[],"data":[]}"#).is_err());
    assert!(parse::<ModelsDoc>(br#"{"data":[{"id":"a","id":"b"}]}"#).is_err());
    let doc = parse::<ModelsDoc>(MODELS).unwrap();
    assert!(matches!(
        catalog_row(&doc, "acme/absent"),
        Err(CatalogError::AbsentModel)
    ));
    let twice = parse::<ModelsDoc>(
        br#"{"data":[{"id":"a/b","canonical_slug":"a/b","context_length":1,"supported_parameters":[]},
                    {"id":"a/b","canonical_slug":"a/b","context_length":1,"supported_parameters":[]}]}"#,
    )
    .unwrap();
    assert!(matches!(
        catalog_row(&twice, "a/b"),
        Err(CatalogError::AmbiguousModel)
    ));
    for literal in ["acme", "Acme/coder", "acme/..", "acme/a/b", "acme:x/coder"] {
        assert!(exact_literal(literal).is_err(), "{literal}");
    }
    // The tag listed with different facts is dropped, not resolved.
    let tags: Vec<_> = evidence().endpoints.into_iter().map(|e| e.tag).collect();
    assert_eq!(tags, ["a/fast", "b/cheap"]);
    let repeated = ReasoningFacts {
        supported_efforts: Some(vec!["low".into(), "low".into()]),
        default_effort: None,
        default_enabled: None,
        supports_max_tokens: None,
        mandatory: None,
    };
    assert!(check_reasoning(&repeated).is_err());
}

#[test]
fn registry_openrouter_admission_uses_only_proving_endpoints() {
    let evidence = evidence();
    // Chat: both endpoints carry tools and max_tokens.
    assert!(evidence.admits(Api::Chat, false));
    // Messages needs tool_choice and auto: only a/fast.
    assert!(evidence.admits(Api::Messages, true));
    let messages = evidence.output_bound(Api::Messages, true).unwrap();
    assert_eq!(messages.get(), 16_384);
    assert_eq!(
        evidence.maximum_projected_input(Api::Messages, true, messages),
        Ok(200_000 - 16_384)
    );
    // Chat without reasoning: b/cheap bounds the output and the prompt.
    let chat = evidence.output_bound(Api::Chat, false).unwrap();
    assert_eq!(chat.get(), 8_192);
    assert_eq!(
        evidence.maximum_projected_input(Api::Chat, false, chat),
        Ok(50_000)
    );
    // A completion bound no endpoint attests is refused.
    let too_big = NonZeroU32::new(30_000).unwrap();
    assert_eq!(
        evidence.maximum_projected_input(Api::Responses, false, too_big),
        Err(AdmissionError::UnprovenCompletionBound)
    );
    let mut none = evidence;
    none.endpoints.retain(|e| e.tag == "b/cheap");
    assert!(!none.admits(Api::Responses, false));
}

#[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
#[tokio::test]
async fn registry_openrouter_discovery_sends_two_pinned_gets() {
    use crate::test_http::{http_response, serve};
    let (client, dial, server) = serve(vec![
        http_response("200 OK", MODELS),
        http_response("200 OK", ENDPOINTS),
    ])
    .await;
    let found = discover_from(&client, &dial, key(), "acme/coder:free")
        .await
        .unwrap();
    assert_eq!(found.context_length, 200_000);
    assert!(found.image_input);
    assert_eq!(found.endpoints.len(), 2);
    let requests = server.await.unwrap();
    let heads: Vec<_> = requests.iter().map(|r| r.to_ascii_lowercase()).collect();
    assert!(
        heads[0].starts_with("get /api/v1/models "),
        "{}",
        requests[0]
    );
    assert!(
        heads[1].starts_with("get /api/v1/models/acme/coder%3afree/endpoints "),
        "{}",
        requests[1]
    );
    assert!(
        heads
            .iter()
            .all(|h| h.contains("authorization: bearer or-k"))
    );

    let (client, dial, server) = serve(Vec::new()).await;
    let error = discover_from(&client, &dial, key(), "acme/../x").await;
    assert!(matches!(error, Err(CatalogError::InvalidLiteral)));
    assert_eq!(server.await.unwrap(), Vec::<String>::new());
}

#[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
#[tokio::test]
async fn registry_openrouter_list_refuses_repeats() {
    use crate::test_http::{http_response, serve};
    let body = br#"{"data":[{"id":"a/b"},{"id":"a/b"}]}"#;
    let (client, dial, _server) = serve(vec![http_response("200 OK", body)]).await;
    assert!(list_from(&client, &dial, key()).await.is_err());
}
