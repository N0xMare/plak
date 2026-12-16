use super::*;
use crate::families::responses::ResponsesDialectProfile;

fn decoder(
    profile: ResponsesDialectProfile,
    limits: ResponsesStreamLimits,
) -> ResponsesFamilySseDecoder {
    let mut data = ResponsesStreamDialectData::codex("m");
    data.profile = profile;
    data.typed_terminal_cutoff = false;
    let mut decoder = ResponsesFamilySseDecoder::new(data, limits);
    decoder
        .parse_event(
            &serde_json::json!({"type":"response.created","response":{"id":"r","model":"m"}}),
        )
        .expect("creation");
    decoder
}

fn frame(json: &str) -> Vec<u8> {
    format!("data: {json}\n\n").into_bytes()
}

#[test]
fn xai_profile_forbids_done_and_requires_typed_terminal() {
    let mut kernel = decoder(
        ResponsesDialectProfile::xai(),
        ResponsesStreamLimits::default(),
    );
    let events = kernel
        .push(&frame(r#"{"type":"response.completed","sequence_number":0,"response":{"object":"response","id":"r","model":"m","status":"completed","output":[]}}"#))
        .unwrap_or_else(|error| panic!("push: {error:?}"));
    assert_eq!(events.len(), 1);
    assert!(kernel.typed_terminal_seen);
    assert!(matches!(
        kernel.push(b"data: [DONE]\n\n"),
        Err(Error::EventAfterTerminal | Error::DonePolicy)
    ));
}

#[test]
fn openrouter_profile_requires_done_after_terminal() {
    let mut kernel = decoder(
        ResponsesDialectProfile::openrouter(),
        ResponsesStreamLimits::default(),
    );
    assert!(
        kernel
            .push(&frame(r#"{"type":"response.completed","sequence_number":0,"response":{"object":"response","id":"r","model":"m","status":"completed","output":[]}}"#))
            .is_ok()
    );
    let mut missing_done = kernel.clone();
    assert!(matches!(missing_done.finish(), Err(Error::DonePolicy)));
    assert!(kernel.push(b"data: [DONE]\n\n").is_ok());
    assert!(kernel.finish().is_ok());
}

#[test]
fn openai_terminal_closes_the_event_boundary_and_ignores_buffered_trailers() {
    let mut kernel = decoder(
        ResponsesDialectProfile::openai_platform(),
        ResponsesStreamLimits::default(),
    );
    kernel.data.typed_terminal_cutoff = true;
    let bytes = concat!(
        "data: {\"type\":\"response.completed\",\"sequence_number\":0,\"response\":{\"object\":\"response\",\"id\":\"r\",\"model\":\"m\",\"status\":\"completed\",\"output\":[]}}\n\n",
        "data: {\"type\":\"opaque.provider.trailer\",\"sequence_number\":1}\n\n",
        "data: [DONE]\n\n"
    );
    let events = kernel
        .push(bytes.as_bytes())
        .unwrap_or_else(|error| panic!("push: {error:?}"));
    assert_eq!(events.len(), 1);
    assert!(events[0].is_terminal());
    assert!(kernel.typed_terminal_seen);
    assert!(!kernel.done_marker_seen);
    assert!(kernel.finish().is_ok());
}

#[test]
fn openai_terminal_cutoff_ignores_malformed_and_over_limit_same_chunk_suffix() {
    let terminal = b"data: {\"type\":\"response.completed\",\"sequence_number\":0,\"response\":{\"object\":\"response\",\"id\":\"r\",\"model\":\"m\",\"status\":\"completed\",\"output\":[]}}\n\n";
    let limits =
        ResponsesStreamLimits::new(256, 512, 16).unwrap_or_else(|error| panic!("limits: {error}"));
    for suffix in [
        &[0xff, b'\n', b'\n'][..],
        &vec![b'x'; limits.max_total_bytes() + 1],
    ] {
        let mut kernel = decoder(ResponsesDialectProfile::openai_platform(), limits);
        kernel.data.typed_terminal_cutoff = true;
        let mut body = terminal.to_vec();
        body.extend_from_slice(suffix);
        let events = kernel
            .push(&body)
            .unwrap_or_else(|error| panic!("push: {error:?}"));
        assert_eq!(events.len(), 1);
        assert!(events[0].is_terminal());
        assert_eq!(kernel.total_bytes, terminal.len());
        assert!(kernel.finish().is_ok());
    }
}

#[test]
fn total_byte_limit_is_enforced() {
    let limits =
        ResponsesStreamLimits::new(32, 40, 16).unwrap_or_else(|error| panic!("limits: {error}"));
    let mut kernel = decoder(ResponsesDialectProfile::xai(), limits);
    let err = kernel
        .push(&[b'x'; 41])
        .err()
        .unwrap_or_else(|| panic!("expected over-limit error"));
    assert_eq!(err, Error::ResourceLimit("total stream bytes"));
}

#[test]
fn openai_auto_dispatch_residual_finish_decodes_unterminated_frame() {
    let mut kernel = decoder(
        ResponsesDialectProfile::openai_platform(),
        ResponsesStreamLimits::default(),
    );
    // No trailing blank line: residual must be auto-dispatched at finish.
    let residual = b"data: {\"type\":\"response.completed\",\"sequence_number\":0,\"response\":{\"object\":\"response\",\"id\":\"r\",\"model\":\"m\",\"status\":\"completed\",\"output\":[]}}\n";
    assert_eq!(
        kernel
            .push(residual)
            .unwrap_or_else(|error| panic!("{error:?}")),
        [] as [Event; 0]
    );
    let events = kernel
        .finish()
        .unwrap_or_else(|error| panic!("finish residual: {error:?}"));
    assert_eq!(events.len(), 1);
    assert!(kernel.typed_terminal_seen);
}

#[test]
fn xai_blank_line_finish_rejects_residual_frame() {
    let mut kernel = decoder(
        ResponsesDialectProfile::xai(),
        ResponsesStreamLimits::default(),
    );
    let residual = b"data: {\"type\":\"response.completed\",\"sequence_number\":0,\"response\":{\"object\":\"response\",\"id\":\"r\",\"model\":\"m\",\"status\":\"completed\",\"output\":[]}}\n";
    assert_eq!(
        kernel
            .push(residual)
            .unwrap_or_else(|error| panic!("{error:?}")),
        [] as [Event; 0]
    );
    assert!(matches!(kernel.finish(), Err(Error::Truncated)));
}
