use super::*;

#[tokio::test]
async fn successful_delivery_does_not_hide_an_observed_protocol_error()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::families::chat_completions::ChatAttemptProtocolError;

    let (mut sender, receiver) = futures_channel::mpsc::channel(1);
    sender.try_send(Err(
        ChatAttemptProtocolError::new("context").with_context_overflow()
    ))?;
    let mut stream = stream::joined_stream(
        errors(),
        crate::openrouter::chat::test_descriptor(),
        VecDeque::new(),
        std::future::ready(Ok(())),
        receiver,
    );
    assert!(
        matches!(stream.next().await, Some(Err(error)) if error.kind() == ModelErrorKind::ContextLimit)
    );
    assert!(stream.next().await.is_none());
    Ok(())
}

#[test]
fn sse_content_type_ignores_parameters_case_and_space() {
    for accepted in [
        "text/event-stream",
        "text/event-stream; charset=utf-8",
        " Text/Event-Stream ;charset=utf-8",
    ] {
        assert!(is_sse_content_type(accepted), "{accepted}");
    }
    for refused in [
        "",
        "application/json",
        "text/event-streams",
        "text/plain; text/event-stream",
    ] {
        assert!(!is_sse_content_type(refused), "{refused}");
    }
}
