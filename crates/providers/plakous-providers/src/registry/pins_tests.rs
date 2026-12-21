use super::*;

const KEY: &[&str] = &["authorization"];

const PINS: &[UpstreamPin] = &[
    pin(
        "https://api.x.ai",
        "POST",
        "/v1/responses",
        PinQuery::None,
        KEY,
    )
    .pooled(),
    pin("https://api.x.ai", "GET", "/v1/models", PinQuery::None, KEY),
    pin(
        "https://api.anthropic.com",
        "GET",
        "/v1/models",
        PinQuery::Keys(&["limit", "after_id"]),
        &["x-api-key"],
    ),
    pin(
        "https://api.openai.com/",
        "GET",
        "/v1/models",
        PinQuery::None,
        KEY,
    ),
];

#[test]
fn credential_names_match_only_the_selected_pin() {
    use crate::auth::custody::{CredentialField, CredentialFields};
    let mut fields = CredentialFields::new();
    assert!(!matches_fields(&PINS[0], &fields));
    fields.push("Authorization", CredentialField::bearer(b"fixture"));
    assert!(matches_fields(&PINS[0], &fields));
    assert!(!matches_fields(&PINS[2], &fields));
    fields.push("authorization", CredentialField::bearer(b"fixture"));
    assert!(!matches_fields(&PINS[0], &fields));
}

#[test]
fn registry_pins_match_exact_urls() {
    let cases = [
        ("POST", "https://api.x.ai/v1/responses", 0),
        ("GET", "https://api.x.ai/v1/models", 1),
        ("GET", "https://api.anthropic.com/v1/models", 2),
        ("GET", "https://api.anthropic.com/v1/models?limit=1000", 2),
        (
            "GET",
            "https://api.anthropic.com/v1/models?limit=1000&after_id=claude-opus-5-5",
            2,
        ),
        // A pin written with a trailing slash still names the bare origin.
        ("GET", "https://api.openai.com/v1/models", 3),
    ];
    for (method, url, row) in cases {
        assert_eq!(pinned_url(PINS, method, url), Ok(&PINS[row]), "{url}");
    }
    assert!(PINS[0].pool_inference && !PINS[1].pool_inference);
}

#[test]
fn registry_pins_refuse_off_pin_urls() {
    for (method, url) in [
        // Wrong method, path, query or host.
        ("GET", "https://api.x.ai/v1/responses"),
        ("POST", "https://api.x.ai/v1/responses/"),
        ("POST", "https://api.x.ai/v1/responses?stream=true"),
        ("POST", "https://api.x.ai/v1/models/../responses"),
        ("POST", "https://api.x.ai/v1/Responses"),
        ("GET", "https://api.x.ai/v1/models?after=x"),
        ("GET", "https://api.anthropic.com/v1/models?limit=1&limit=2"),
        ("GET", "https://api.anthropic.com/v1/models?cursor=1"),
        ("GET", "https://api.x.ai.evil.test/v1/models"),
        ("GET", "https://evil.test/api.x.ai/v1/models"),
        ("GET", "https://chatgpt.com/v1/models"),
        // Spellings of a pinned URL that are not its canonical form.
        ("GET", "http://api.x.ai/v1/models"),
        ("GET", "HTTPS://api.x.ai/v1/models"),
        ("GET", "https://API.X.AI/v1/models"),
        ("GET", "https://api.x.ai:443/v1/models"),
        ("GET", "https://api.x.ai:/v1/models"),
        ("GET", "https://api.x.ai:0443/v1/models"),
        ("GET", "https://user@api.x.ai/v1/models"),
        ("GET", "https://api.x.ai./v1/models"),
        ("GET", "https://api.x.ai/v1/models#frag"),
        ("GET", "https://api.x.ai/v1/models "),
        ("GET", "https://api.x.ai"),
        ("GET", "https://[::1]/v1/models"),
        ("GET", ""),
    ] {
        assert_eq!(pinned_url(PINS, method, url), Err(OffPin), "{method} {url}");
    }
}

#[test]
fn registry_pin_urls_split_only_canonical_forms() {
    assert_eq!(
        split_url("https://api.x.ai/v1/models?a=b"),
        Some(("https://api.x.ai", "/v1/models?a=b"))
    );
    assert_eq!(
        split_url("https://localhost:8443/"),
        Some(("https://localhost:8443", "/"))
    );
    assert_eq!(split_url("https://a.test/a#b"), None);
    assert_eq!(split_url("https://a.test/a\tb"), None);
    assert_eq!(split_url("https://a.test"), None);
    assert!(!OffPin.to_string().contains("x.ai"));
}
